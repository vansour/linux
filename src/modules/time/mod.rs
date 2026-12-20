//! 模块: 时间时区。
//!
//! 两件事：把系统时区设对（改的是「怎么看时间」），把系统时钟校准
//! （改的是「时间本身」）。只动 /etc/localtime 与 /etc/timezone；
//! 硬件时钟与 /etc/adjtime 一律不碰。

pub mod ntp;
pub mod tz;

use crate::log;
use crate::modules::system::run_submenu;
use crate::sys::distro::Distro;
use crate::ui;
use std::io::Write;

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "时间时区",
        &[
            "状态查看",
            "设置时区",
            "启用自动校时",
            "关闭自动校时",
            "立即校时",
        ],
        &[status, set_tz, ntp_on, ntp_off, ntp_sync],
    )
}

fn status(d: &Distro) {
    let mut out = std::io::stdout();

    ui::section(&mut out, "当前时间");
    // 本进程若带着 TZ 环境变量，date 显示的是 TZ 的结果而不是系统时区 ——
    // 这正是「改了时区却没生效」最常见的误诊来源，先把它摆出来。
    if let Ok(tz_env) = std::env::var("TZ") {
        let _ = writeln!(
            out,
            "  本地时间 {}  {}",
            crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z"),
            ui::colored("33", &format!("← 受环境变量 TZ={tz_env} 影响"))
        );
    } else {
        let _ = writeln!(
            out,
            "  本地时间 {}",
            crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
        );
    }
    let _ = writeln!(
        out,
        "  UTC 时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S")
    );
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ui::kv(&mut out, "时间戳", &epoch.to_string());

    ui::section(&mut out, "时区");
    let cur = tz::tz_current();
    match &cur {
        Some(tz) => ui::kv(&mut out, "时区", &tz::tz_label(tz)),
        None => ui::kv(&mut out, "时区", "读不出名字"),
    }
    ui::kv(&mut out, "来源", &tz::tz_source_label());

    let localtime = tz::localtime();
    match std::fs::symlink_metadata(&localtime) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(&localtime)
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            ui::kv(
                &mut out,
                &localtime.display().to_string(),
                &format!("符号链接 → {target}"),
            );
            if !localtime.exists() {
                let _ = writeln!(
                    out,
                    "  {}",
                    ui::colored("33", "但链接已失效（date 会静默按 UTC 走）")
                );
            }
        }
        Ok(meta) if meta.is_file() => {
            ui::kv(
                &mut out,
                &localtime.display().to_string(),
                &format!(
                    "普通文件（{} 字节的时区副本）",
                    std::fs::metadata(&localtime).map(|m| m.len()).unwrap_or(0)
                ),
            );
        }
        _ => ui::kv(
            &mut out,
            &localtime.display().to_string(),
            "不存在（等同 UTC）",
        ),
    }

    let tzf = tz::tzfile();
    if let Some(text) = crate::sys::fs::read_to_string(&tzf) {
        ui::kv(
            &mut out,
            &tzf.display().to_string(),
            text.lines().next().unwrap_or(""),
        );
    } else {
        ui::kv(&mut out, &tzf.display().to_string(), "不存在");
    }

    if let Some(c) = &cur {
        if !tz::tz_valid(c) {
            let _ = writeln!(
                out,
                "  {}",
                ui::colored(
                    "33",
                    &format!(
                        "时区名 {c} 在 {} 下没有对应的时区文件，这个时区可能已失效",
                        tz::zoneinfo().display()
                    )
                )
            );
        }
    }

    ntp::status(&mut out);

    ui::section(&mut out, "当前时间");
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );

    ui::section(&mut out, "时区数据库");
    let zoneinfo = tz::zoneinfo();
    if zoneinfo.is_dir() {
        ui::kv(&mut out, "目录", &zoneinfo.display().to_string());
        ui::kv(
            &mut out,
            "时区文件",
            &format!("{} 个", count_zoneinfo(&zoneinfo)),
        );
    } else {
        ui::kv(
            &mut out,
            "目录",
            &format!("{}（不存在，需要安装 tzdata）", zoneinfo.display()),
        );
    }

    let _ = d;
}

fn count_zoneinfo(base: &std::path::Path) -> usize {
    let mut n = 0;
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if tz::is_tzfile(&p) {
                n += 1;
            }
        }
    }
    n
}

fn set_tz(d: &Distro) {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    tz::set_tz_ui(d);
}

fn ntp_on(d: &Distro) {
    ntp::enable(d);
}

fn ntp_off(_d: &Distro) {
    ntp::disable();
}

fn ntp_sync(_d: &Distro) {
    let _ = ntp::sync_now();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoneinfo_count_is_stable() {
        let base = std::path::Path::new("/usr/share/zoneinfo");
        if base.is_dir() {
            assert!(count_zoneinfo(base) > 100);
        }
    }
}
