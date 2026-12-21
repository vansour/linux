//! 模块: 系统信息。全部只读。

use crate::sys::distro::Distro;
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::ui;
use std::io::Write;
use std::path::Path;

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "系统信息",
        &["系统概览", "CPU 内存", "磁盘空间", "网络接口"],
        &[overview, resource, disk, network_iface],
    )
}

type Leaf = fn(&Distro);

pub fn run_submenu(d: &Distro, title: &str, items: &[&str], fns: &[Leaf]) -> i32 {
    loop {
        let mut out = std::io::stdout();
        ui::screen(&mut out, d);
        let Some(choice) = ui::menu(&mut out, title, items, "← 返回上级") else {
            return 0;
        };
        ui::screen(&mut out, d);
        ui::title(
            &mut out,
            items[choice].split('|').next().unwrap_or(items[choice]),
        );
        fns[choice](d);
        ui::pause("按回车键返回...");
    }
}

fn page(d: &Distro, title: &str) {
    let mut out = std::io::stdout();
    ui::screen(&mut out, d);
    ui::title(&mut out, title);
}

fn meminfo(key: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let rest = rest.trim_start_matches(':').trim();
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn human_kb(kb: u64) -> String {
    if kb >= 1_073_741_824 {
        format!("{:.1} TB", kb as f64 / 1_073_741_824.0)
    } else if kb >= 1_048_576 {
        format!("{:.1} GB", kb as f64 / 1_048_576.0)
    } else if kb >= 1024 {
        format!("{:.0} MB", kb as f64 / 1024.0)
    } else {
        format!("{kb} KB")
    }
}

fn pct_color(pct: u64) -> &'static str {
    if pct >= 90 {
        "1;31"
    } else if pct >= 70 {
        "1;33"
    } else {
        "32"
    }
}

fn uptime_human() -> Option<String> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: u64 = text.split('.').next()?.parse().ok()?;
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    let mut out = String::new();
    if d > 0 {
        out.push_str(&format!("{d}天"));
    }
    if h > 0 {
        out.push_str(&format!("{h}小时"));
    }
    out.push_str(&format!("{m}分"));
    Some(out)
}

fn load_avg() -> Option<String> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut it = text.split_whitespace();
    let a = it.next()?;
    let b = it.next()?;
    let c = it.next()?;
    Some(format!("{a} / {b} / {c}"))
}

fn virt_type() -> String {
    if !crate::sys::have_cmd("systemd-detect-virt") {
        return "未知".into();
    }
    let r = RealExec.capture(&cmd(["systemd-detect-virt"]));
    let v = r.stdout.trim();
    if v.is_empty() {
        "未知".into()
    } else if v == "none" {
        "物理机".into()
    } else {
        v.to_string()
    }
}

fn cpu_model() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") else {
        return "未知".into();
    };
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("model name") {
            let v = v.trim_start_matches(':').trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    for line in text.lines() {
        if (line.starts_with("Hardware") || line.starts_with("cpu model"))
            && let Some((_, v)) = line.split_once(':')
        {
            return v.trim().to_string();
        }
    }
    "未知".into()
}

fn cpu_cores() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let logical = text.lines().filter(|l| l.starts_with("processor")).count() as u64;
    let logical = if logical == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get() as u64)
            .unwrap_or(0)
    } else {
        logical
    };

    let mut seen = std::collections::HashSet::new();
    let mut phys_id = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("physical id") {
            phys_id = v.trim_start_matches(':').trim().to_string();
        } else if let Some(v) = line.strip_prefix("core id") {
            let core = v.trim_start_matches(':').trim();
            seen.insert(format!("{phys_id}:{core}"));
        }
    }
    let physical = if seen.is_empty() {
        logical
    } else {
        seen.len() as u64
    };
    (physical, logical)
}

fn cpu_jiffies() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let line = line.strip_prefix("cpu")?;
    let mut total = 0u64;
    let mut idle = 0u64;
    for (i, f) in line.split_whitespace().enumerate() {
        let n: u64 = f.parse().unwrap_or(0);
        total += n;
        if i == 3 || i == 4 {
            idle += n;
        }
    }
    Some((total, idle))
}

fn cpu_usage() -> Option<f64> {
    let (t1, i1) = cpu_jiffies()?;
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (t2, i2) = cpu_jiffies()?;
    let dt = t2.saturating_sub(t1);
    if dt == 0 {
        return None;
    }
    let di = i2.saturating_sub(i1);
    Some((1.0 - di as f64 / dt as f64) * 100.0)
}

fn overview(d: &Distro) {
    let mut out = std::io::stdout();
    page(d, "系统概览");
    ui::section(&mut out, "主机");
    ui::kv(&mut out, "主机名", &d.hostname);
    ui::kv(
        &mut out,
        "运行时长",
        &uptime_human().unwrap_or_else(|| "未知".into()),
    );
    ui::kv(
        &mut out,
        "启动时间",
        &boot_time().unwrap_or_else(|| "未知".into()),
    );
    ui::kv(
        &mut out,
        "负载",
        &format!(
            "{}   (1/5/15 分钟)",
            load_avg().unwrap_or_else(|| "未知".into())
        ),
    );

    ui::section(&mut out, "系统");
    let version = if d.version.is_empty() {
        String::new()
    } else {
        format!(" {}", d.version)
    };
    ui::kv(&mut out, "发行版", &format!("{}{}", d.name, version));
    ui::kv(
        &mut out,
        "代号",
        if d.codename.is_empty() {
            "未知"
        } else {
            &d.codename
        },
    );
    ui::kv(&mut out, "内核", &d.kernel);
    ui::kv(&mut out, "架构", &d.arch);
    ui::kv(&mut out, "虚拟化", &virt_type());

    ui::section(&mut out, "时间");
    ui::kv(&mut out, "系统时间", &now("%Y-%m-%d %H:%M:%S"));
    ui::kv(&mut out, "时区", &now("%Z %z"));
}

fn boot_time() -> Option<String> {
    if crate::sys::have_cmd("uptime") {
        let r = RealExec.capture(&cmd(["uptime", "-s"]));
        if r.success() && !r.stdout.trim().is_empty() {
            return Some(r.stdout.trim().to_string());
        }
    }
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: u64 = text.split('.').next()?.parse().ok()?;
    let boot = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs()
        .saturating_sub(secs);
    Some(fmt_time(boot, "%Y-%m-%d %H:%M:%S", true))
}

pub fn now(fmt: &str) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    fmt_time(secs, fmt, true)
}

/// 与 now 相同，但按 UTC 解释，供「UTC 时间」这类标注使用。
pub fn now_utc(fmt: &str) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    fmt_time(secs, fmt, false)
}

fn fmt_time(secs: u64, fmt: &str, local: bool) -> String {
    unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        let ok = if local {
            libc::localtime_r(&t, &mut tm)
        } else {
            libc::gmtime_r(&t, &mut tm)
        };
        if ok.is_null() {
            return String::new();
        }
        let Ok(cfmt) = std::ffi::CString::new(fmt) else {
            return String::new();
        };
        let mut buf = [0u8; 256];
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            cfmt.as_ptr(),
            &tm,
        );
        if n == 0 {
            return String::new();
        }
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

fn resource(d: &Distro) {
    let mut out = std::io::stdout();
    page(d, "CPU 内存");
    let (physical, logical) = cpu_cores();
    ui::section(&mut out, "CPU");
    ui::kv(&mut out, "型号", &cpu_model());
    ui::kv(
        &mut out,
        "核心",
        &format!("{physical} 物理 / {logical} 逻辑"),
    );
    let usage = cpu_usage()
        .map(|u| format!("{u:.1}"))
        .unwrap_or_else(|| "?".into());
    let _ = writeln!(
        out,
        "  {} {}%{}   {}",
        ui::dim(&ui::pad_right("占用", 14)),
        usage,
        ui::colored("0", ""),
        ui::dim("(采样 0.5 秒)")
    );

    ui::section(&mut out, "内存");
    if let (Some(total), Some(avail)) = (meminfo("MemTotal"), meminfo("MemAvailable")) {
        let used = total.saturating_sub(avail);
        let pct = (used * 100).checked_div(total).unwrap_or(0);
        ui::kv(&mut out, "总量", &human_kb(total));
        let _ = writeln!(
            out,
            "  {} {}{} ({}%)",
            ui::dim(&ui::pad_right("已用", 14)),
            ui::colored(pct_color(pct), &human_kb(used)),
            ui::colored("0", ""),
            pct
        );
        ui::kv(&mut out, "可用", &human_kb(avail));
    } else {
        let _ = writeln!(out, "  {}", ui::dim("读不到 /proc/meminfo"));
    }

    ui::section(&mut out, "Swap");
    let stotal = meminfo("SwapTotal").unwrap_or(0);
    let sfree = meminfo("SwapFree").unwrap_or(0);
    if stotal == 0 {
        let _ = writeln!(out, "  {}", ui::dim("未启用"));
    } else {
        let sused = stotal.saturating_sub(sfree);
        let spct = sused * 100 / stotal;
        ui::kv(&mut out, "总量", &human_kb(stotal));
        let _ = writeln!(
            out,
            "  {} {}{} ({}%)",
            ui::dim(&ui::pad_right("已用", 14)),
            ui::colored(pct_color(spct), &human_kb(sused)),
            ui::colored("0", ""),
            spct
        );
    }
}

const DF_EXCLUDES: &[&str] = &[
    "-x", "tmpfs", "-x", "devtmpfs", "-x", "squashfs", "-x", "efivarfs", "-x", "ramfs", "-x",
    "overlay",
];

fn disk(d: &Distro) {
    let mut out = std::io::stdout();
    page(d, "磁盘空间");

    ui::section(&mut out, "容量");
    let header = format!(
        "{} {} {} {} {}",
        ui::pad_right("挂载点", 22),
        ui::pad_right("容量", 10),
        ui::pad_right("已用", 10),
        ui::pad_right("可用", 10),
        "使用率"
    );
    let _ = writeln!(out, "  {}", ui::dim(&header));

    let mut base: Vec<String> = cmd(["df", "-hP"]);
    base.extend(DF_EXCLUDES.iter().map(|s| s.to_string()));
    let r = RealExec.capture(&base);
    if !r.success() {
        let _ = writeln!(out, "  {}", ui::dim("df 不可用"));
        return;
    }
    print_df(&mut out, &r.stdout);

    ui::section(&mut out, "inode");
    let header = format!(
        "{} {} {} {} {}",
        ui::pad_right("挂载点", 22),
        ui::pad_right("总量", 10),
        ui::pad_right("已用", 10),
        ui::pad_right("可用", 10),
        "使用率"
    );
    let _ = writeln!(out, "  {}", ui::dim(&header));

    let mut ib: Vec<String> = cmd(["df", "-iP"]);
    ib.extend(DF_EXCLUDES.iter().map(|s| s.to_string()));
    let r = RealExec.capture(&ib);
    if r.success() {
        print_df(&mut out, &r.stdout);
    }

    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("已过滤 tmpfs / devtmpfs / overlay 等非真实文件系统")
    );
}

fn print_df(out: &mut impl Write, text: &str) {
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.first() == Some(&"Filesystem") || parts.len() < 6 {
            continue;
        }
        let (size, used, avail, pct) = (parts[1], parts[2], parts[3], parts[4]);
        let mnt = parts[5..].join(" ");
        let pct_num = pct.trim_end_matches('%').parse::<u64>().unwrap_or(0);
        let _ = writeln!(
            out,
            "  {} {} {} {} {}",
            ui::pad_right(&mnt, 22),
            ui::pad_right(size, 10),
            ui::pad_right(used, 10),
            ui::pad_right(avail, 10),
            ui::colored(pct_color(pct_num), &ui::pad_right(pct, 5)),
        );
    }
}

fn phys_links() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "lo" {
                continue;
            }
            if e.path().join("device").exists() {
                out.push(name);
            }
        }
    }
    out.sort();
    out
}

fn iface_up(name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/sys/class/net/{name}/flags")) else {
        return false;
    };
    let s = text.trim().trim_start_matches("0x");
    u64::from_str_radix(s, 16)
        .map(|f| f & 1 != 0)
        .unwrap_or(false)
}

fn iface_addrs(name: &str) -> String {
    let r = RealExec.capture(&cmd(["ip", "-o", "addr", "show", "dev", name]));
    let mut parts = Vec::new();
    for line in r.stdout.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 4 {
            parts.push(format!("{} {}", f[2], f[3]));
        }
    }
    parts.join(" ")
}

fn network_iface(d: &Distro) {
    let mut out = std::io::stdout();
    page(d, "网络接口");

    ui::section(&mut out, "网卡");
    if !crate::sys::have_cmd("ip") {
        let r = RealExec.capture(&cmd(["hostname", "-I"]));
        ui::kv(&mut out, "IP 地址", r.stdout.trim());
        let _ = writeln!(out, "  {}", ui::dim("未安装 iproute2，无法列出各网卡明细"));
    } else {
        for dev in phys_links() {
            let state = if iface_up(&dev) {
                ui::colored("32", "up")
            } else {
                ui::dim("down")
            };
            let mut addrs = iface_addrs(&dev);
            if addrs.is_empty() {
                addrs = ui::dim("(无地址)");
            }
            let _ = writeln!(
                out,
                "  {} {}  {}",
                ui::colored("1;36", &ui::pad_right(&dev, 14)),
                state,
                addrs
            );
        }
    }

    ui::section(&mut out, "默认路由");
    if crate::sys::have_cmd("ip") {
        let r = RealExec.capture(&cmd(["ip", "route", "show", "default"]));
        if r.stdout.trim().is_empty() {
            let _ = writeln!(out, "  {}", ui::dim("无默认路由"));
        } else {
            for line in r.stdout.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
    } else {
        let _ = writeln!(out, "  {}", ui::dim("需要 iproute2"));
    }

    ui::section(&mut out, "DNS");
    let resolv = std::env::var("RESOLV_CONF").unwrap_or_else(|_| "/etc/resolv.conf".into());
    let ns = dns_servers(Path::new(&resolv));
    if ns.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("未配置"));
    } else {
        for s in &ns {
            let _ = writeln!(out, "  {s}");
        }
        if let Ok(target) = std::fs::read_link(&resolv) {
            let _ = writeln!(
                out,
                "  {}{} → {}{}",
                ui::dim(""),
                resolv,
                std::fs::canonicalize(&resolv)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| target.display().to_string()),
                ui::dim("")
            );
        }
    }
    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("公网 IP 请直接看网卡地址；本功能不会发起任何外部请求。")
    );
}

fn dns_servers(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let rest = t.strip_prefix("nameserver")?;
            let v = rest.split_whitespace().next()?;
            Some(v.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_units() {
        assert_eq!(human_kb(512), "512 KB");
        assert_eq!(human_kb(2048), "2 MB");
        assert_eq!(human_kb(1_048_576), "1.0 GB");
    }

    #[test]
    fn pct_colors() {
        assert_eq!(pct_color(95), "1;31");
        assert_eq!(pct_color(75), "1;33");
        assert_eq!(pct_color(10), "32");
    }

    #[test]
    fn dns_parse() {
        let dir = std::env::temp_dir().join(format!("lt-dns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("resolv.conf");
        std::fs::write(
            &f,
            "search x\nnameserver 1.1.1.1\nnameserver  8.8.8.8 # c\n",
        )
        .unwrap();
        assert_eq!(dns_servers(&f), vec!["1.1.1.1", "8.8.8.8"]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod tests_time {
    use super::*;

    #[test]
    fn utc_and_local_formats_are_honoured() {
        let local = now("%Y-%m-%d %H:%M:%S");
        let utc = now_utc("%Y-%m-%d %H:%M:%S");
        assert_eq!(local.len(), 19, "本地时间格式不对: {local}");
        assert_eq!(utc.len(), 19, "UTC 时间格式不对: {utc}");
    }

    #[test]
    fn percent_z_renders_timezone_name() {
        let with_z = now_utc("%H:%M %Z");
        assert!(with_z.len() > 3, "%%Z 没有渲染: {with_z}");
        assert!(with_z.contains("UTC") || with_z.contains("GMT"));
    }

    #[test]
    fn unknown_directive_not_silently_swallowed() {
        // 旧实现只认识几种写死的格式，其它一律退回固定格式；
        // 现在交给 strftime，%s 应能拿到时间戳。
        let s = now_utc("%s");
        assert!(s.parse::<u64>().is_ok(), "%s 未生效: {s}");
    }
}
