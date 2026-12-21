//! 模块: 网络设置。
//!
//! 只管内核网络参数（BBR / 队列规则 / 缓冲区 / 并发）。
//! DNS 与 /etc/resolv.conf 归 systemd-resolved 模块，两者不重叠。
//! 按「全新部署」语义：清空 $SYSCTL_D 下所有 .conf，重新生成一份配置。

use crate::error::Result;
use crate::log;
use crate::modules::system::run_submenu;
use crate::snapshot::FileSnapshot;
use crate::sys::distro::Distro;
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::sys::fs;
use crate::ui;
use crate::watchdog::Watchdog;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const WATCHDOG_UNIT: &str = "vansour-network-rollback";
const WATCHDOG_DELAY: u64 = 120;

fn sysctl_conf() -> PathBuf {
    std::env::var("SYSCTL_CONF")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/sysctl.conf"))
}

fn sysctl_d() -> PathBuf {
    std::env::var("SYSCTL_D")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/sysctl.d"))
}

fn net_conf() -> PathBuf {
    std::env::var("NET_CONF")
        .map(PathBuf::from)
        .unwrap_or_else(|_| sysctl_d().join("99-vansour-network.conf"))
}

fn state_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("NET_STATE_DIR").unwrap_or_else(|_| "/run/vansour-network".to_string()),
    )
}

/// 待删除清单：$SYSCTL_D 下所有 .conf，除了本脚本与其它模块的托管文件。
fn list_conflicts() -> Vec<PathBuf> {
    let dir = sysctl_d();
    let mut keep: Vec<String> = vec![
        file_name(&net_conf()),
        file_name(&PathBuf::from(
            std::env::var("OTHER_SYSCTL_CONF").unwrap_or_else(|_| "99-vansour-swap.conf".into()),
        )),
        file_name(&PathBuf::from(
            std::env::var("OTHER_SYSCTL_CONF_LEGACY")
                .unwrap_or_else(|_| "99-linux-toolkit-swap.conf".into()),
        )),
    ];
    keep.dedup();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "conf"))
        .filter(|p| {
            let name = file_name(p);
            !keep.contains(&name)
        })
        .collect();
    out.sort();
    out
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn bbr_supported() -> bool {
    let Ok(text) = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_available_congestion_control")
    else {
        return false;
    };
    text.split_whitespace().any(|w| w == "bbr")
}

fn ensure_bbr_module() -> bool {
    if bbr_supported() {
        return true;
    }
    if !crate::sys::have_cmd("modprobe") {
        return false;
    }
    let _ = std::process::Command::new("modprobe")
        .arg("tcp_bbr")
        .output();
    if !bbr_supported() {
        return false;
    }
    if Path::new("/etc/modules-load.d").is_dir() {
        let _ = std::fs::write("/etc/modules-load.d/bbr.conf", "tcp_bbr\n");
    }
    true
}

#[derive(Debug, Clone)]
pub struct BbrPlan {
    pub bw: u64,
    pub rtt: u64,
    pub buf: u64,
    pub def: u64,
    pub netdev_backlog: u64,
    pub file_max: u64,
    pub bdp_raw: u64,
}

impl BbrPlan {
    pub fn compute(bw: u64, rtt: u64, cur_file_max: u64) -> Self {
        let mut bdp = bw * rtt * 125;
        bdp = bdp.clamp(212_992, 536_870_912);
        let mut def = bdp / 4;
        def = def.clamp(87_380, 4_194_304);
        let mut nback = bw * 64;
        nback = nback.clamp(1000, 300_000);
        let fmax = cur_file_max.max(1_048_576);
        Self {
            bw,
            rtt,
            buf: bdp,
            def,
            netdev_backlog: nback,
            file_max: fmax,
            bdp_raw: bw * rtt * 125,
        }
    }

    pub fn render(&self) -> String {
        format!(
            "# 由 Linux 一键配置脚本生成，请勿手工编辑\n\
# 依据: 带宽 {} Mbps，延迟 {} ms\n\
# BDP = {} × {} × 125 = {} 字节（未截断值）\n\
\n\
# ---- 拥塞控制 ----\n\
net.core.default_qdisc = fq\n\
net.ipv4.tcp_congestion_control = bbr\n\
\n\
# ---- 缓冲区（按 BDP 计算，{} 字节）----\n\
net.core.rmem_max = {}\n\
net.core.wmem_max = {}\n\
net.ipv4.tcp_rmem = 4096 {} {}\n\
net.ipv4.tcp_wmem = 4096 {} {}\n\
net.ipv4.tcp_slow_start_after_idle = 0\n\
net.ipv4.tcp_notsent_lowat = 131072\n\
net.ipv4.tcp_mtu_probing = 1\n\
\n\
# ---- 高并发 ----\n\
net.core.somaxconn = 65535\n\
net.ipv4.tcp_max_syn_backlog = 65535\n\
net.core.netdev_max_backlog = {}\n\
net.ipv4.ip_local_port_range = 1024 65535\n\
net.ipv4.tcp_tw_reuse = 1\n\
net.ipv4.tcp_fin_timeout = 15\n\
net.ipv4.tcp_syncookies = 1\n\
net.ipv4.tcp_max_tw_buckets = 65536\n\
net.ipv4.tcp_fastopen = 3\n\
fs.file-max = {}\n",
            self.bw,
            self.rtt,
            self.bw,
            self.rtt,
            self.bdp_raw,
            self.buf,
            self.buf,
            self.buf,
            self.def,
            self.buf,
            self.def,
            self.buf,
            self.netdev_backlog,
            self.file_max
        )
    }
}

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(d, "网络设置", &["网络优化"], &[net_optimize])
}

fn net_optimize(d: &Distro) {
    run_submenu(d, "网络优化", &["全新部署"], &[net_deploy_leaf]);
}

fn net_deploy_leaf(_d: &Distro) {
    net_deploy();
}

fn sysctl_get(key: &str) -> String {
    let r = RealExec.capture(&cmd(["sysctl", "-n", key]));
    r.stdout.trim().to_string()
}

fn net_snapshot(dest: &Path) -> Result<FileSnapshot> {
    let mut snap = FileSnapshot::new(dest)?;
    let mut paths: Vec<PathBuf> = list_conflicts();
    let sc = sysctl_conf();
    let nc = net_conf();
    if sc.exists() {
        paths.push(sc);
    }
    paths.push(nc);
    let refs: Vec<&Path> = paths.iter().map(|p| p.as_path()).collect();
    snap.capture(&refs)?;
    Ok(snap)
}

pub fn rollback_from(dir: &Path) -> Result<()> {
    rollback(dir)
}

fn rollback(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        log::warn(&format!("找不到现场快照 {}，无法自动回滚。", dir.display()));
        crate::bail!("快照不存在");
    }
    let snap = load_snapshot(dir)?;
    snap.restore()?;
    let _ = std::process::Command::new("sysctl")
        .arg("--system")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    log::ok("回滚完成。");
    Ok(())
}

/// 从已有快照目录重新构造并还原（回滚子进程用）。
fn load_snapshot(root: &Path) -> Result<FileSnapshot> {
    // 快照清单格式：序号\t存在标记\t路径；数据在 data/序号
    let manifest = std::fs::read_to_string(root.join("items"))?;
    let mut items = Vec::new();
    for line in manifest.lines() {
        let mut parts = line.splitn(3, '\t');
        let (_idx, existed, path) = match (parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(b), Some(c)) => (a, b, c),
            _ => continue,
        };
        items.push((PathBuf::from(path), existed == "1"));
    }
    Ok(FileSnapshot::from_parts(root.to_path_buf(), items))
}

fn verify(buf: &str) -> std::result::Result<(), String> {
    let cc = sysctl_get("net.ipv4.tcp_congestion_control");
    if cc != "bbr" {
        return Err(format!("拥塞控制算法未生效: 期望 bbr，实际 {cc}"));
    }
    let qd = sysctl_get("net.core.default_qdisc");
    if qd != "fq" {
        return Err(format!("队列规则未生效: 期望 fq，实际 {qd}"));
    }
    let rm = sysctl_get("net.core.rmem_max");
    if rm != buf {
        return Err(format!("rmem_max 未生效: 期望 {buf}，实际 {rm}"));
    }
    let wm = sysctl_get("net.core.wmem_max");
    if wm != buf {
        return Err(format!("wmem_max 未生效: 期望 {buf}，实际 {wm}"));
    }
    Ok(())
}

/// 当前是否处于「中断即回滚」的部署窗口。信号线程常驻，靠这个标志
/// 判断该回滚还是该按默认行为退出 —— 每次部署都新起线程会让处理器
/// 越积越多，而且部署之后的 Ctrl-C 会被吞掉或误触已删除快照的回滚。
static ARMED: AtomicBool = AtomicBool::new(false);
static SIGNAL_THREAD: std::sync::Once = std::sync::Once::new();
static SNAP_TARGET: std::sync::Mutex<Option<(PathBuf, String)>> = std::sync::Mutex::new(None);

fn arm_interrupt(snap_dir: PathBuf, unit: String) {
    if let Ok(mut t) = SNAP_TARGET.lock() {
        *t = Some((snap_dir, unit));
    }
    ARMED.store(true, Ordering::SeqCst);
    SIGNAL_THREAD.call_once(|| {
        std::thread::spawn(move || {
            let Ok(mut signals) = signal_hook::iterator::Signals::new([
                signal_hook::consts::SIGINT,
                signal_hook::consts::SIGTERM,
                signal_hook::consts::SIGHUP,
            ]) else {
                return;
            };
            for sig in signals.forever() {
                if !ARMED.load(Ordering::SeqCst) {
                    // 不在部署窗口内：恢复该信号的默认行为，别把它吞掉
                    let _ = signal_hook::low_level::emulate_default_handler(sig);
                    continue;
                }
                let target = SNAP_TARGET.lock().ok().and_then(|t| t.clone());
                let Some((dir, unit)) = target else {
                    continue;
                };
                println!();
                log::warn("收到中断信号，正在还原网络配置...");
                stop_watchdog(&unit);
                let _ = rollback(&dir);
                log::info("已恢复到变更前的配置。");
                std::process::exit(130);
            }
        });
    });
}

fn disarm_interrupt() {
    ARMED.store(false, Ordering::SeqCst);
    if let Ok(mut t) = SNAP_TARGET.lock() {
        *t = None;
    }
}

fn stop_watchdog(unit: &str) {
    for u in [format!("{unit}.timer"), format!("{unit}.service")] {
        let _ = std::process::Command::new("systemctl")
            .args(["stop", &u])
            .output();
        let _ = std::process::Command::new("systemctl")
            .args(["reset-failed", &u])
            .output();
    }
}

fn net_deploy() {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();
    ui::title(&mut out, "网络优化 · 全新部署");

    if !bbr_supported() {
        log::warn("当前内核未提供 bbr，尝试加载内核模块 ...");
        if !ensure_bbr_module() {
            log::err("内核不支持 BBR（需要 4.9 以上且已编译 tcp_bbr）。");
            log::info(&format!(
                "当前可用算法: {}",
                std::fs::read_to_string("/proc/sys/net/ipv4/tcp_available_congestion_control")
                    .unwrap_or_default()
                    .trim()
            ));
            return;
        }
        log::ok("已加载 tcp_bbr 模块");
    }
    ui::kv(&mut out, "内核", &crate::sys::distro::detect().kernel);
    ui::kv(
        &mut out,
        "当前算法",
        &sysctl_get("net.ipv4.tcp_congestion_control"),
    );
    ui::kv(
        &mut out,
        "当前队列规则",
        &sysctl_get("net.core.default_qdisc"),
    );
    println!();
    ui::pause("按回车键继续...");

    ui::title(&mut out, "全新部署 · 参数");
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("带宽和延迟用来计算 BDP（带宽延迟积），决定缓冲区大小。")
    );
    let _ = writeln!(
        out,
        "  {}\n",
        ui::dim("填错会导致缓冲区过大浪费内存或过小跑不满带宽。")
    );

    let bw = loop {
        let Some(s) = ui::ask("服务器带宽 (Mbps)", "") else {
            log::info("输入中断，已取消。");
            return;
        };
        if let Ok(n) = s.parse::<u64>()
            && (1..=100_000).contains(&n)
        {
            break n;
        }
        log::warn("请输入 1-100000 之间的整数（Mbps）");
    };
    let rtt = loop {
        let Some(s) = ui::ask("网络延迟 (ms)", "") else {
            log::info("输入中断，已取消。");
            return;
        };
        if let Ok(n) = s.parse::<u64>()
            && (1..=5000).contains(&n)
        {
            break n;
        }
        log::warn("请输入 1-5000 之间的整数（毫秒）");
    };

    let cur_file_max = sysctl_get("fs.file-max").parse::<u64>().unwrap_or(0);
    let plan = BbrPlan::compute(bw, rtt, cur_file_max);

    let victims = list_conflicts();
    ui::title(&mut out, "确认变更");
    ui::section(&mut out, "计算依据");
    ui::kv(&mut out, "带宽", &format!("{bw} Mbps"));
    ui::kv(&mut out, "延迟", &format!("{rtt} ms"));
    ui::kv(&mut out, "BDP", &format!("{} 字节", plan.bdp_raw));
    ui::kv(
        &mut out,
        "缓冲区",
        &format!(
            "{} 字节 ({:.1} MB)",
            plan.buf,
            plan.buf as f64 / 1_048_576.0
        ),
    );

    ui::section(
        &mut out,
        &format!("将要删除（{} 下全部配置）", sysctl_d().display()),
    );
    if victims.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    } else {
        for f in &victims {
            let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), f.display());
        }
    }
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("不带 .conf 的文件（如 README.sysctl）不属于配置文件，不在删除范围。")
    );

    let sc = sysctl_conf();
    if sc.exists() {
        ui::section(&mut out, "将要删除");
        let _ = writeln!(
            out,
            "  {} {}（在加载顺序上排在 sysctl.d/ 之后，会盖掉新配置）",
            ui::colored("31", "-"),
            sc.display()
        );
        let _ = writeln!(out, "  {}", ui::dim("其中与本功能无关的设置也会一并丢弃。"));
    }

    let nc = net_conf();
    ui::section(&mut out, &format!("将要写入 {}", nc.display()));
    for line in plan.render().lines() {
        let _ = writeln!(out, "  {line}");
    }

    println!();
    log::warn("全新部署：上述配置将被清空重建，不做备份，不可撤销。");
    if !ui::confirm("确认执行?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    let dir = state_dir();
    ui::title(&mut out, "应用配置");
    let snap = match net_snapshot(&dir) {
        Ok(s) => s,
        Err(e) => {
            log::err(&format!("无法保存现场快照，为安全起见不做任何修改: {e}"));
            return;
        }
    };

    // 看门狗必须在动手前挂上：覆盖 SSH 断线、kill -9 等信号处理够不到的情况
    let wd = Watchdog::new("network", WATCHDOG_UNIT, WATCHDOG_DELAY, &dir);
    if let Err(e) = wd.arm() {
        log::err(&format!("{e}，为避免失联不做任何修改。"));
        return;
    }
    arm_interrupt(dir.clone(), WATCHDOG_UNIT.to_string());

    for f in &victims {
        match std::fs::remove_file(f) {
            Ok(()) => log::ok(&format!("已删除 {}", f.display())),
            Err(e) => log::err(&format!("删除失败: {} ({e})", f.display())),
        }
    }
    if sc.exists() {
        match std::fs::remove_file(&sc) {
            Ok(()) => log::ok(&format!("已删除 {}", sc.display())),
            Err(e) => log::err(&format!(
                "删除 {} 失败，其中的设置可能盖住新配置: {e}",
                sc.display()
            )),
        }
    }

    if let Err(e) = fs::install_keep_mode(&nc, plan.render().as_bytes()) {
        log::err(&format!("写入失败，正在回滚... ({e})"));
        stop_watchdog(WATCHDOG_UNIT);
        let _ = snap.restore();
        let _ = std::fs::remove_dir_all(&dir);
        disarm_interrupt();
        return;
    }
    log::ok(&format!("已写入 {}", nc.display()));

    ui::section(&mut out, "加载并验证");
    let _ = std::process::Command::new("sysctl")
        .arg("--system")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let buf_str = plan.buf.to_string();
    match verify(&buf_str) {
        Ok(()) => {
            log::ok("网络优化已生效。");
            let _ = wd.confirm();
            let _ = wd.cleanup();

            ui::section(&mut out, "当前状态");
            ui::kv(
                &mut out,
                "拥塞控制",
                &sysctl_get("net.ipv4.tcp_congestion_control"),
            );
            ui::kv(&mut out, "队列规则", &sysctl_get("net.core.default_qdisc"));
            ui::kv(&mut out, "rmem_max", &sysctl_get("net.core.rmem_max"));
            ui::kv(&mut out, "wmem_max", &sysctl_get("net.core.wmem_max"));
            ui::kv(&mut out, "somaxconn", &sysctl_get("net.core.somaxconn"));
            ui::kv(
                &mut out,
                "netdev_backlog",
                &sysctl_get("net.core.netdev_max_backlog"),
            );
            log::info("已建立的连接沿用旧算法，新建连接才走 BBR。");
        }
        Err(why) => {
            log::err(&format!("验证未通过（{why}），正在回滚..."));
            stop_watchdog(WATCHDOG_UNIT);
            let _ = snap.restore();
            let _ = std::fs::remove_dir_all(&dir);
            log::warn("回滚后请手动检查: sysctl -n net.ipv4.tcp_congestion_control");
        }
    }
    disarm_interrupt();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdp_floor_and_ceiling() {
        let p = BbrPlan::compute(1, 1, 0);
        assert_eq!(p.buf, 212_992);
        let p = BbrPlan::compute(100_000, 5000, 0);
        assert_eq!(p.buf, 536_870_912);
    }

    #[test]
    fn def_is_quarter_with_clamps() {
        let p = BbrPlan::compute(1000, 100, 0);
        // 1000*100*125 = 12_500_000
        assert_eq!(p.buf, 12_500_000);
        assert_eq!(p.def, 3_125_000);
        let p = BbrPlan::compute(1000, 5000, 0);
        assert_eq!(p.def, 4_194_304, "def 上限 4 MiB");
    }

    #[test]
    fn netdev_backlog_clamped() {
        assert_eq!(BbrPlan::compute(1, 1, 0).netdev_backlog, 1000);
        assert_eq!(BbrPlan::compute(100_000, 1, 0).netdev_backlog, 300_000);
    }

    #[test]
    fn file_max_never_lowered() {
        assert_eq!(
            BbrPlan::compute(10, 10, 9_223_372_036_854_775_807).file_max,
            9_223_372_036_854_775_807
        );
        assert_eq!(BbrPlan::compute(10, 10, 0).file_max, 1_048_576);
    }

    #[test]
    fn render_contains_key_lines() {
        let s = BbrPlan::compute(100, 30, 0).render();
        assert!(s.contains("net.ipv4.tcp_congestion_control = bbr"));
        assert!(s.contains("net.core.default_qdisc = fq"));
        assert!(s.contains("net.ipv4.tcp_slow_start_after_idle = 0"));
        assert!(s.contains("fs.file-max = 1048576"));
        assert!(s.ends_with('\n'));
    }
}
