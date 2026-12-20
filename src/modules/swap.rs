//! 模块: Swap 管理（zram）。
//!
//! 用 systemd-zram-generator 管理压缩内存盘作为 swap。
//! 「配置 zram」一步到位：先清空所有 swap（文件、分区、fstab 条目），
//! 再写 /etc/systemd/zram-generator.conf 并验证 /dev/zram0 生效。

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

const WATCHDOG_UNIT: &str = "vansour-swap-rollback";
const WATCHDOG_DELAY: u64 = 120;
const SWAPPINESS: u64 = 100;

fn env_path(key: &str, default: &str) -> PathBuf {
    PathBuf::from(std::env::var(key).unwrap_or_else(|_| default.to_string()))
}

fn zram_conf() -> PathBuf {
    env_path("SWAP_ZRAM_CONF", "/etc/systemd/zram-generator.conf")
}
fn zram_conf_d() -> PathBuf {
    env_path("SWAP_ZRAM_CONF_D", "/etc/systemd/zram-generator.conf.d")
}
fn state_dir() -> PathBuf {
    env_path("SWAP_STATE_DIR", "/run/vansour-swap")
}
fn sysctl_conf() -> PathBuf {
    env_path("SWAP_SYSCTL_CONF", "/etc/sysctl.d/99-vansour-swap.conf")
}
fn sysctl_legacy() -> PathBuf {
    env_path(
        "SWAP_SYSCTL_LEGACY",
        "/etc/sysctl.d/99-linux-toolkit-swap.conf",
    )
}
fn fstab() -> PathBuf {
    env_path("SWAP_FSTAB", "/etc/fstab")
}
fn swap_file() -> PathBuf {
    env_path("SWAP_FILE", "/swapfile")
}

// ------------------------------------------------------------
// 取数
// ------------------------------------------------------------
pub fn mem_mb() -> Result<u64> {
    let text = std::fs::read_to_string("/proc/meminfo")?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest
                .split_whitespace()
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            if kb >= 2048 {
                return Ok(kb / 1024);
            }
        }
    }
    crate::bail!("读不到 /proc/meminfo 里的 MemTotal，算不出 zram 大小")
}

pub fn zram_size_mb() -> Result<u64> {
    let mem = mem_mb()?;
    Ok(mem.max(65) - 1)
}

fn human_mb(m: u64) -> String {
    if m >= 1_048_576 {
        format!("{:.1} TB", m as f64 / 1_048_576.0)
    } else if m >= 1024 {
        format!("{:.1} GB", m as f64 / 1024.0)
    } else {
        format!("{m} MB")
    }
}

fn human_kb(k: u64) -> String {
    if k >= 1_048_576 {
        format!("{:.1} GB", k as f64 / 1_048_576.0)
    } else if k >= 1024 {
        format!("{:.0} MB", k as f64 / 1024.0)
    } else {
        format!("{k} KB")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapEntry {
    pub path: String,
    pub kind: String,
}

/// /proc/swaps 的条目（跳过表头）。
pub fn active_swaps() -> Vec<SwapEntry> {
    let Ok(text) = std::fs::read_to_string("/proc/swaps") else {
        return Vec::new();
    };
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let path = it.next()?.to_string();
            let kind = it.next().unwrap_or("").to_string();
            Some(SwapEntry { path, kind })
        })
        .collect()
}

/// 文件形式的 swap（普通路径，非块设备）
pub fn active_files() -> Vec<String> {
    active_swaps()
        .into_iter()
        .filter(|s| s.path.starts_with('/') && !s.path.starts_with("/dev/"))
        .map(|s| s.path)
        .collect()
}

pub fn zram_devices() -> Vec<String> {
    active_swaps()
        .into_iter()
        .filter(|s| s.path.starts_with("/dev/zram"))
        .map(|s| s.path)
        .collect()
}

pub fn zram_sysfs_mb(dev: &str) -> Option<u64> {
    let name = dev.rsplit('/').next()?;
    let bytes: u64 = std::fs::read_to_string(format!("/sys/block/{name}/disksize"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(bytes / 1_048_576)
}

/// fstab 中第三字段为 swap 的行（1 起行号, 原文）。
pub fn fstab_swap_lines(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 3 && f[2] == "swap" {
                Some((i + 1, l.to_string()))
            } else {
                None
            }
        })
        .collect()
}

/// 从 fstab 删除 swap 行，其余内容逐字节保留。
pub fn strip_fstab_swaps(text: &str) -> String {
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let f: Vec<&str> = body.split_whitespace().collect();
        let is_swap = f.len() >= 3 && f[2] == "swap";
        if !is_swap {
            out.push_str(line);
        }
    }
    out
}

// ------------------------------------------------------------
// zram 配置渲染
// ------------------------------------------------------------
pub fn render_zram_conf(size_mb: u64) -> String {
    format!(
        "# 由 Linux 一键配置脚本生成，请勿手工编辑\n\
# 生成方式: 「Swap 管理 → 配置 zram」\n\
#\n\
# 大小 = 内存 MB − 1（当前为 {size_mb} MB）。\n\
# zram-size 里的 ram 是 MiB 单位的 MemTotal。\n\n\
[zram0]\n\
zram-size = ram - 1\n\
swap-priority = 100\n"
    )
}

pub fn render_sysctl() -> String {
    format!(
        "# 由 Linux 一键配置脚本生成\n\
# 有 zram 时 swappiness 调高：换出到内存盘比换出到磁盘便宜。\n\
vm.swappiness = {SWAPPINESS}\n"
    )
}

fn zram_generator_present() -> bool {
    Path::new("/usr/lib/systemd/system-generators/zram-generator").is_file()
}

fn zram_pkg_installed(d: &Distro) -> bool {
    match d.family {
        Family::Debian => RealExec
            .capture(&cmd([
                "dpkg-query",
                "-W",
                "-f=${Status}",
                "systemd-zram-generator",
            ]))
            .stdout
            .contains("install ok installed"),
        Family::Rhel => RealExec
            .capture(&cmd(["rpm", "-q", "systemd-zram-generator"]))
            .success(),
        _ => false,
    }
}

fn swapoff_all() -> bool {
    let mut ok = true;
    for e in active_swaps() {
        let r = RealExec.run(&cmd(["swapoff", &e.path]));
        if r.success() {
            log::ok(&format!("已关闭 {}（{}）", e.path, e.kind));
        } else {
            log::err(&format!("swapoff {} 失败", e.path));
            ok = false;
        }
    }
    ok
}

/// 清空全部 swap：swapoff → 删文件 → 清 fstab swap 行。
/// swapoff 之后 /proc/swaps 就空了，所以文件清单必须先抓。
fn clear_all() -> bool {
    let files = active_files();
    let mut ok = swapoff_all();

    let mut all_files = files.clone();
    let sf = swap_file();
    if sf.exists() && !all_files.iter().any(|f| Path::new(f) == sf) {
        all_files.push(sf.display().to_string());
    }
    for f in &all_files {
        match std::fs::remove_file(f) {
            Ok(()) => log::ok(&format!("已删除 {f}")),
            Err(e) => {
                if Path::new(f).exists() {
                    log::err(&format!("删除 {f} 失败（{e}）"));
                    ok = false;
                }
            }
        }
    }

    let fs_path = fstab();
    if let Some(text) = fs::read_to_string(&fs_path) {
        if !fstab_swap_lines(&text).is_empty() {
            let new = strip_fstab_swaps(&text);
            match fs::install_keep_mode(&fs_path, new.as_bytes()) {
                Ok(()) => log::ok(&format!("已移除 {} 中的 swap 条目", fs_path.display())),
                Err(e) => {
                    log::err(&format!("清理 {} 失败（{e}）", fs_path.display()));
                    ok = false;
                }
            }
        }
    }
    ok
}

fn show_table(out: &mut impl Write) {
    let header = format!(
        "{} {} {} {} {}",
        ui::pad_right("名称", 26),
        ui::pad_right("类型", 8),
        ui::pad_right("大小", 10),
        ui::pad_right("已用", 10),
        "优先级"
    );
    let _ = writeln!(out, "  {}", ui::dim(&header));
    let Ok(text) = std::fs::read_to_string("/proc/swaps") else {
        return;
    };
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 5 {
            continue;
        }
        let size = f[2].parse::<u64>().unwrap_or(0);
        let used = f[3].parse::<u64>().unwrap_or(0);
        let _ = writeln!(
            out,
            "  {} {} {} {} {}",
            ui::pad_right(f[0], 26),
            ui::pad_right(f[1], 8),
            ui::pad_right(&human_kb(size), 10),
            ui::pad_right(&human_kb(used), 10),
            f[4]
        );
    }
}

fn show_result(out: &mut impl Write) {
    ui::section(out, "内存与 swap");
    let r = RealExec.capture(&cmd(["free", "-h"]));
    if r.success() {
        for line in r.stdout.lines() {
            let _ = writeln!(out, "  {line}");
        }
    } else if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if line.starts_with("MemTotal:")
                || line.starts_with("MemAvailable:")
                || line.starts_with("SwapTotal:")
                || line.starts_with("SwapFree:")
            {
                let _ = writeln!(out, "  {line}");
            }
        }
    }

    ui::section(out, "zram 设备");
    let r = RealExec.capture(&cmd(["zramctl"]));
    if r.success() {
        if r.stdout.trim().is_empty() {
            let _ = writeln!(out, "  {}", ui::dim("没有活动的 zram 设备"));
        } else {
            for line in r.stdout.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
    } else {
        let _ = writeln!(out, "  {}", ui::dim("未安装 zramctl"));
    }

    if let Some(mb) = zram_sysfs_mb("/dev/zram0") {
        ui::kv(out, "zram0 容量", &human_mb(mb));
    }
    ui::kv(out, "vm.swappiness", &sysctl_n("vm.swappiness"));
    if let Ok(text) = std::fs::read_to_string("/sys/block/zram0/comp_algorithm") {
        let comp = text
            .trim()
            .rsplit('[')
            .next()
            .and_then(|s| s.split(']').next())
            .unwrap_or("");
        if !comp.is_empty() {
            ui::kv(out, "压缩算法", comp);
        }
    }
}

fn sysctl_n(key: &str) -> String {
    let r = RealExec.capture(&cmd(["sysctl", "-n", key]));
    if r.success() {
        r.stdout.trim().to_string()
    } else {
        "未知".into()
    }
}

// ------------------------------------------------------------
// 快照 / 回滚
// ------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct SwapfileRecord {
    pub path: String,
    pub size: u64,
}

fn snapshot_extra_files() -> Vec<PathBuf> {
    let mut v = vec![zram_conf(), sysctl_conf(), sysctl_legacy()];
    if let Ok(entries) = std::fs::read_dir(zram_conf_d()) {
        let mut extra: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        extra.sort();
        v.extend(extra);
    }
    v
}

fn snapshot(dir: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    fs::ensure_dir(dir, 0o700)?;

    let victims = snapshot_extra_files();
    let refs: Vec<&Path> = victims.iter().map(|p| p.as_path()).collect();
    let mut snap = FileSnapshot::new(&dir.join("conf"))?;
    snap.capture(&refs)?;

    let active: Vec<String> = active_swaps().into_iter().map(|s| s.path).collect();
    std::fs::write(dir.join("active_swaps"), active.join("\n") + "\n")?;

    let fstab_path = fstab();
    if let Some(bytes) = fs::read_bytes(&fstab_path) {
        std::fs::write(dir.join("fstab"), &bytes)?;
        std::fs::write(dir.join("fstab_existed"), b"1\n")?;
    } else {
        std::fs::write(dir.join("fstab_existed"), b"0\n")?;
    }

    let mut records: Vec<SwapfileRecord> = Vec::new();
    for f in active_files() {
        if let Ok(meta) = std::fs::metadata(&f) {
            records.push(SwapfileRecord {
                path: f,
                size: meta.len(),
            });
        }
    }
    let sf = swap_file();
    if sf.exists() && !records.iter().any(|r| Path::new(&r.path) == sf) {
        if let Ok(meta) = std::fs::metadata(&sf) {
            records.push(SwapfileRecord {
                path: sf.display().to_string(),
                size: meta.len(),
            });
        }
    }
    let mut csv = String::new();
    for r in &records {
        csv.push_str(&format!("{}\t{}\n", r.path, r.size));
    }
    std::fs::write(dir.join("swapfiles"), csv)?;
    Ok(())
}

pub fn rollback_from(dir: &Path) -> Result<()> {
    restore(dir)
}

fn restore(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        log::warn(&format!("找不到现场快照 {}，无法自动回滚。", dir.display()));
        crate::bail!("快照不存在");
    }
    log::info("正在回滚到变更前的状态...");

    for dev in zram_devices() {
        let _ = RealExec.run(&cmd(["swapoff", &dev]));
    }

    restore_conf(dir)?;

    let fstab_path = fstab();
    let existed = std::fs::read_to_string(dir.join("fstab_existed"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if existed {
        if let Ok(bytes) = std::fs::read(dir.join("fstab")) {
            let _ = fs::install_keep_mode(&fstab_path, &bytes);
        }
    } else {
        let _ = std::fs::remove_file(&fstab_path);
    }

    let active_text = std::fs::read_to_string(dir.join("active_swaps")).unwrap_or_default();
    if let Ok(text) = std::fs::read_to_string(dir.join("swapfiles")) {
        for line in text.lines() {
            let mut it = line.split('\t');
            let (Some(path), Some(size)) = (it.next(), it.next()) else {
                continue;
            };
            let size: u64 = size.parse().unwrap_or(0);
            if !Path::new(path).exists() && size > 0 {
                let _ = RealExec.run(&cmd(["fallocate", "-l", &size.to_string(), path]));
                let _ = RealExec.run(&cmd(["chmod", "600", path]));
                let _ = RealExec.run(&cmd(["mkswap", path]));
            }
            if active_text.lines().any(|l| l == path) {
                let _ = RealExec.run(&cmd(["swapon", path]));
            }
        }
    }

    for entry in active_swaps() {
        let _ = entry;
    }
    for path in active_text.lines() {
        if process_is_active_swap(path) {
            continue;
        }
        if Path::new(path).exists() {
            let _ = RealExec.run(&cmd(["swapon", path]));
        }
    }

    systemctl(&["daemon-reload"]);
    systemctl(&["restart", "systemd-zram-setup@zram0.service"]);
    log::ok("回滚完成。");
    Ok(())
}

fn process_is_active_swap(path: &str) -> bool {
    active_swaps().iter().any(|s| s.path == path)
}

fn restore_conf(dir: &Path) -> Result<()> {
    let manifest = std::fs::read_to_string(dir.join("conf/items"))?;
    let mut items = Vec::new();
    for line in manifest.lines() {
        let mut parts = line.splitn(3, '\t');
        if let (Some(_), Some(existed), Some(path)) = (parts.next(), parts.next(), parts.next()) {
            items.push((PathBuf::from(path), existed == "1"));
        }
    }
    let snap = FileSnapshot::from_parts(dir.join("conf"), items);
    snap.restore()
}

fn systemctl(args: &[&str]) {
    let _ = std::process::Command::new("systemctl")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn verify_zram() -> std::result::Result<(), String> {
    if zram_devices().is_empty() {
        return Err("/proc/swaps 里没有 /dev/zramN".to_string());
    }
    Ok(())
}

// ------------------------------------------------------------
// 界面
// ------------------------------------------------------------
pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "Swap 管理",
        &["状态查看", "配置 zram"],
        &[status, enable],
    )
}

fn status(d: &Distro) {
    let _ = d;
    let mut out = std::io::stdout();

    ui::section(&mut out, "内存");
    match mem_mb() {
        Ok(mem) => {
            ui::kv(&mut out, "物理内存", &format!("{mem} MB"));
            ui::kv(
                &mut out,
                "建议 zram",
                &format!(
                    "{}  (内存 {mem} MB − 1 MB)",
                    human_mb(zram_size_mb().unwrap_or(0))
                ),
            );
        }
        Err(_) => ui::kv(&mut out, "物理内存", "读不到"),
    }

    ui::section(&mut out, "当前生效的 Swap");
    if active_swaps().is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("未启用任何 swap"));
    } else {
        show_table(&mut out);
    }

    ui::section(&mut out, "zram");
    if zram_pkg_installed(d) {
        ui::kv(&mut out, "软件包", "systemd-zram-generator 已安装");
    } else {
        ui::kv(&mut out, "软件包", "systemd-zram-generator 未安装");
    }
    let devs = zram_devices().join(" ");
    ui::kv(
        &mut out,
        "已生效设备",
        if devs.is_empty() { "无" } else { &devs },
    );
    if zram_conf().exists() {
        ui::kv(&mut out, "配置文件", &zram_conf().display().to_string());
    } else {
        ui::kv(&mut out, "配置文件", "未写入");
    }
    if let Some(mb) = zram_sysfs_mb("/dev/zram0") {
        ui::kv(&mut out, "zram0 大小", &human_mb(mb));
    }

    ui::section(&mut out, "Swappiness");
    ui::kv(&mut out, "当前值", &sysctl_n("vm.swappiness"));
    if sysctl_conf().exists() {
        ui::kv(&mut out, "本脚本配置", &sysctl_conf().display().to_string());
    } else {
        ui::kv(&mut out, "本脚本配置", "未写入");
    }

    ui::section(&mut out, "旧的文件形式 Swap");
    let files = active_files();
    if files.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    } else {
        for f in &files {
            let _ = writeln!(out, "  {f}");
        }
        let _ = writeln!(out, "  {}", ui::dim("可执行「配置 zram」把它们换成 zram"));
    }

    let sf = swap_file();
    if sf.exists() {
        ui::kv(&mut out, &sf.display().to_string(), "存在");
    }
    if let Some(text) = fs::read_to_string(&fstab()) {
        for (_n, line) in fstab_swap_lines(&text) {
            let _ = writeln!(
                out,
                "  {}{} {line}",
                ui::colored("33", "fstab:"),
                ui::colored("0", "")
            );
        }
    }
}

fn enable(d: &Distro) {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();
    ui::title(&mut out, "配置 zram");

    if !Path::new("/run/systemd/system").is_dir() {
        log::err("zram-generator 需要 systemd，当前系统未运行 systemd。");
        return;
    }
    let Ok(mem) = mem_mb() else {
        log::err("读不到 /proc/meminfo 里的 MemTotal，算不出 zram 大小。");
        return;
    };
    let size = mem.max(65) - 1;

    ui::section(&mut out, "当前状态");
    ui::kv(&mut out, "物理内存", &format!("{mem} MB"));
    ui::kv(
        &mut out,
        "将分配",
        &format!("{}  (内存 {mem} MB − 1 MB)", human_mb(size)),
    );
    ui::kv(&mut out, "优先级", "100（高于磁盘 swapfile）");
    let devs = zram_devices().join(" ");
    ui::kv(
        &mut out,
        "当前 zram",
        if devs.is_empty() { "无" } else { &devs },
    );

    let swaps = active_swaps();
    let fstab_rows = fs::read_to_string(&fstab())
        .map(|t| fstab_swap_lines(&t))
        .unwrap_or_default();

    ui::section(&mut out, "将关闭并移除的全部 swap（彻底切到 zram）");
    if swaps.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    } else {
        for e in &swaps {
            let _ = writeln!(out, "  {} {}（{}）", ui::colored("31", "-"), e.path, e.kind);
        }
        let _ = writeln!(
            out,
            "  {}",
            ui::dim("指向普通文件的条目，文件本身也会被删除。")
        );
    }
    let sf = swap_file();
    if sf.exists() && !swaps.iter().any(|s| Path::new(&s.path) == sf) {
        let _ = writeln!(
            out,
            "  {} {}（未启用，仅文件存在）",
            ui::colored("31", "-"),
            sf.display()
        );
    }

    ui::section(&mut out, &format!("将从 {} 移除的条目", fstab().display()));
    if fstab_rows.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    } else {
        for (n, line) in &fstab_rows {
            let _ = writeln!(out, "  {} 第 {} 行: {}", ui::colored("31", "-"), n, line);
        }
    }

    ui::section(&mut out, "将写入");
    ui::kv(&mut out, "文件", &zram_conf().display().to_string());
    for line in render_zram_conf(size).lines() {
        let _ = writeln!(out, "  {line}");
    }

    ui::section(&mut out, "将删除的配置（全新部署）");
    let mut found = false;
    if zram_conf().exists() {
        found = true;
        let _ = writeln!(
            out,
            "  {} {}",
            ui::colored("31", "-"),
            zram_conf().display()
        );
    }
    if let Ok(entries) = std::fs::read_dir(zram_conf_d()) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                found = true;
                let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), p.display());
            }
        }
    }
    if sysctl_legacy().exists() {
        found = true;
        let _ = writeln!(
            out,
            "  {} {}（旧版本文件）",
            ui::colored("31", "-"),
            sysctl_legacy().display()
        );
    }
    if !found {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    }

    ui::section(&mut out, "将同时设置");
    let _ = writeln!(
        out,
        "  {} swappiness = {}（换出到内存盘比换出到磁盘便宜）",
        ui::colored("32", "*"),
        SWAPPINESS
    );

    ui::section(&mut out, "不会改动");
    let _ = writeln!(out, "  {}", ui::dim("不卸载任何软件包，不动分区表"));
    let _ = writeln!(out, "  {}", ui::dim("swap 分区只 swapoff、不删除分区本身"));
    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("清理期间到 zram 生效前，系统没有 swap 可用。")
    );

    println!();
    if !ui::confirm("确认配置 zram?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    let dir = state_dir();
    ui::title(&mut out, "配置 zram · 执行");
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
    let wd = Watchdog::new("swap", WATCHDOG_UNIT, WATCHDOG_DELAY, &dir);
    if let Err(e) = wd.arm() {
        log::err(&format!("{e}"));
        let _ = wd.cleanup();
        return;
    }

    if !zram_generator_present() {
        ui::section(&mut out, "安装 systemd-zram-generator");
        let _ = crate::sys::pkg::install(&RealExec, d, &["systemd-zram-generator"]);
        if !zram_generator_present() {
            log::err("安装后仍找不到 zram-generator，正在回滚...");
            let _ = wd.cleanup();
            let _ = restore(&dir);
            return;
        }
        log::ok("已安装 systemd-zram-generator");
    }

    ui::section(&mut out, "清空所有 swap");
    if !clear_all() {
        log::err("清理 swap 未能全部完成，正在回滚...");
        let _ = wd.cleanup();
        let _ = restore(&dir);
        return;
    }
    log::ok("已清空全部 swap。");

    ui::section(&mut out, "写入配置");
    let _ = fs::clear_dir_keep(&zram_conf_d(), Some(&zram_conf()));
    if let Err(e) = fs::install_keep_mode(&zram_conf(), render_zram_conf(size).as_bytes()) {
        log::err(&format!(
            "写入 {} 失败，正在回滚... ({e})",
            zram_conf().display()
        ));
        let _ = wd.cleanup();
        let _ = restore(&dir);
        return;
    }
    log::ok(&format!("已写入 {}", zram_conf().display()));

    if let Err(e) = fs::install_keep_mode(&sysctl_conf(), render_sysctl().as_bytes()) {
        log::err(&format!(
            "写入 {} 失败，正在回滚... ({e})",
            sysctl_conf().display()
        ));
        let _ = wd.cleanup();
        let _ = restore(&dir);
        return;
    }
    if sysctl_legacy().exists() {
        if std::fs::remove_file(sysctl_legacy()).is_ok() {
            log::ok(&format!("已移除旧配置文件 {}", sysctl_legacy().display()));
        } else {
            log::warn(&format!(
                "移除 {} 失败，请手动删除",
                sysctl_legacy().display()
            ));
        }
    }
    log::ok(&format!("已写入 {}", sysctl_conf().display()));

    ui::section(&mut out, "生成 zram 设备");
    systemctl(&["daemon-reload"]);
    let _ = std::process::Command::new("systemctl")
        .args(["start", "systemd-zram-setup@zram0.service"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = std::process::Command::new("sysctl")
        .arg("--system")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    ui::section(&mut out, "验证");
    let mut why = String::new();
    let mut ok = false;
    for _ in 0..20 {
        match verify_zram() {
            Ok(()) => {
                ok = true;
                break;
            }
            Err(e) => why = e,
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !ok {
        log::err(&format!("验证未通过（{why}），正在回滚..."));
        log::info("排查: systemctl status systemd-zram-setup@zram0.service");
        log::info("      zramctl");
        let _ = wd.cleanup();
        let _ = restore(&dir);
        return;
    }
    log::ok("zram 已生效。");

    ui::section(&mut out, "当前状态");
    show_table(&mut out);

    show_result(&mut out);
    ui::section(&mut out, "确认");
    println!();
    log::warn("以上为应用后的实际状态，核对无误后确认。");
    log::warn(&format!(
        "若 {WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚。"
    ));
    println!();
    if ui::confirm("swap 是否正常？", true) {
        let _ = wd.confirm();
        let _ = wd.cleanup();
        log::ok("已确认，看门狗已撤销。");
    } else {
        log::info("正在立即回滚（不等看门狗）...");
        let _ = wd.cleanup();
        let _ = restore(&dir);
        return;
    }

    let sw = sysctl_n("vm.swappiness");
    if sw == SWAPPINESS.to_string() {
        log::ok(&format!("vm.swappiness = {sw}"));
    } else {
        log::warn(&format!(
            "vm.swappiness 实际是 {sw}，不是 {SWAPPINESS} —— 有更高优先级的配置盖住了它。"
        ));
        log::info(
            "排查: sysctl -n vm.swappiness; grep -rn swappiness /etc/sysctl.conf /etc/sysctl.d/",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fstab_swap_filter_preserves_other_lines() {
        let text = "# comment\nUUID=a / ext4 defaults 0 1\n/swapfile none swap sw 0 0\n/dev/sdb1 none swap defaults 0 0\ntmpfs /tmp tmpfs defaults 0 0\n";
        let out = strip_fstab_swaps(text);
        assert_eq!(
            out,
            "# comment\nUUID=a / ext4 defaults 0 1\ntmpfs /tmp tmpfs defaults 0 0\n"
        );
    }

    #[test]
    fn fstab_swap_lines_report_lineno() {
        let text = "a b c\n/swapfile none swap sw 0 0\n";
        assert_eq!(
            fstab_swap_lines(text),
            vec![(2, "/swapfile none swap sw 0 0".to_string())]
        );
    }

    #[test]
    fn zram_conf_contents() {
        let s = render_zram_conf(1023);
        assert!(s.contains("[zram0]"));
        assert!(s.contains("zram-size = ram - 1"));
        assert!(s.contains("swap-priority = 100"));
        assert!(s.contains("当前为 1023 MB"));
    }

    #[test]
    fn sysctl_contents() {
        assert!(render_sysctl().contains("vm.swappiness = 100"));
    }

    #[test]
    fn log_equal_parse() {
        assert_eq!(human_mb(1024), "1.0 GB");
        assert_eq!(human_mb(512), "512 MB");
        assert_eq!(human_kb(2048), "2 MB");
    }
}
