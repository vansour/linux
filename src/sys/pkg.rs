use crate::log;
use crate::sys::distro::{Distro, Family};
use crate::sys::exec::{Exec, cmd};

/// 刷新软件源缓存。
pub fn refresh(exec: &dyn Exec, d: &Distro) -> bool {
    match d.family {
        Family::Debian => exec.run(&cmd(["apt-get", "update", "-qq"])).success(),
        Family::Rhel => {
            exec.run(&cmd(["dnf", "makecache", "-q"])).success()
                || exec.run(&cmd(["yum", "makecache", "-q"])).success()
        }
        Family::Arch => exec.run(&cmd(["pacman", "-Sy", "--noconfirm"])).success(),
        Family::Alpine => exec.run(&cmd(["apk", "update"])).success(),
        Family::Suse => exec
            .run(&cmd(["zypper", "--non-interactive", "refresh"]))
            .success(),
        Family::Unknown => {
            log::warn("未知发行版家族，跳过软件源刷新");
            false
        }
    }
}

/// 安装软件包。
pub fn install(exec: &dyn Exec, d: &Distro, pkgs: &[&str]) -> bool {
    if pkgs.is_empty() {
        return true;
    }
    let mut v: Vec<String> = Vec::new();
    match d.family {
        Family::Debian => {
            v.extend(cmd(["apt-get", "install", "-y", "--no-install-recommends"]));
        }
        Family::Rhel => {
            let mut a = cmd(["dnf", "install", "-y"]);
            a.extend(pkgs.iter().map(|s| s.to_string()));
            if exec.run(&a).success() {
                return true;
            }
            v.extend(cmd(["yum", "install", "-y"]));
        }
        Family::Arch => v.extend(cmd(["pacman", "-S", "--noconfirm", "--needed"])),
        Family::Alpine => v.extend(cmd(["apk", "add", "--no-cache"])),
        Family::Suse => v.extend(cmd(["zypper", "--non-interactive", "install"])),
        Family::Unknown => {
            log::err(&format!("不支持自动安装，请手动安装: {}", pkgs.join(" ")));
            return false;
        }
    }
    v.extend(pkgs.iter().map(|s| s.to_string()));
    exec.run(&v).success()
}

pub fn ensure(exec: &dyn Exec, d: &Distro, command: &str, pkgs: &[&str]) -> bool {
    if crate::sys::have_cmd(command) {
        return true;
    }
    log::info(&format!("缺少 {command}，正在安装依赖..."));
    install(exec, d, pkgs) && crate::sys::have_cmd(command)
}

/// 卸载预览里出现这些包就整体中止——与包管理无关，丢了会伤系统。
/// 按包名精确比对（允许 :arch 后缀与 -版本 后缀），不做子串匹配，
/// 以免误伤 systemd-resolved / systemd-timesyncd 这类应当允许的包。
pub const PURGE_FORBIDDEN: &[&str] = &[
    "systemd",
    "openssh-server",
    "linux-image",
    "grub",
    "initramfs-tools",
    "e2fsprogs",
];

/// 检查卸载清单是否包含关键包。命中返回包名，否则 None。
pub fn purge_guard(removal: &str, forbidden: &[&str]) -> Option<String> {
    for line in removal.lines() {
        for tok in line.split_whitespace() {
            let name = tok.split(':').next().unwrap_or(tok);
            for bad in forbidden {
                if name == *bad || name.starts_with(&format!("{bad}-")) {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

/// 解析 apt-get remove -s 输出里 "The following packages will be REMOVED:" 段。
/// 每行按词拆开，遇到统计行或空行即结束。
pub fn parse_apt_remove_simulate(out: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut in_section = false;
    for line in out.lines() {
        let t = line.trim();
        if !in_section {
            if t == "The following packages will be REMOVED:" {
                in_section = true;
            }
            continue;
        }
        if t.is_empty()
            || t.chars().next().is_some_and(|c| c.is_ascii_digit()) && t.contains("upgraded")
        {
            break;
        }
        for w in t.split_whitespace() {
            result.push(w.to_string());
        }
    }
    result
}

/// 模拟卸载，返回将被移除的包列表。
pub fn remove_simulate(exec: &dyn Exec, d: &Distro, pkgs: &[&str]) -> Vec<String> {
    if pkgs.is_empty() {
        return Vec::new();
    }
    match d.family {
        Family::Debian => {
            let mut a = cmd(["apt-get", "remove", "-s", "--"]);
            a.extend(pkgs.iter().map(|s| s.to_string()));
            let r = exec.run(&a);
            parse_apt_remove_simulate(&r.stdout)
        }
        // dnf 输出格式不稳定，只显示目标包
        _ => pkgs.iter().map(|s| s.to_string()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_blocks_systemd() {
        assert_eq!(
            purge_guard("systemd", PURGE_FORBIDDEN).as_deref(),
            Some("systemd")
        );
    }

    #[test]
    fn guard_blocks_prefixed_systemd_units() {
        // 与 bash 版的 `$bad-*` 前缀规则一致：systemd-resolved 也会被拦下。
        // 这是有意的 fail-closed —— 两个模块都依赖这两个服务，
        // 卸载清单里一旦出现它们，中止才是正确结果。
        assert_eq!(
            purge_guard("systemd-resolved", PURGE_FORBIDDEN).as_deref(),
            Some("systemd-resolved")
        );
        assert_eq!(
            purge_guard("systemd-timesyncd", PURGE_FORBIDDEN).as_deref(),
            Some("systemd-timesyncd")
        );
    }

    #[test]
    fn guard_allows_unrelated_packages() {
        assert_eq!(purge_guard("dnsmasq unbound chrony", PURGE_FORBIDDEN), None);
    }

    #[test]
    fn guard_handles_arch_suffix() {
        assert_eq!(
            purge_guard("systemd:amd64", PURGE_FORBIDDEN).as_deref(),
            Some("systemd")
        );
    }

    #[test]
    fn guard_multiline() {
        let removal = "dnsmasq\nunbound\nsystemd\nfoo";
        assert_eq!(
            purge_guard(removal, PURGE_FORBIDDEN).as_deref(),
            Some("systemd")
        );
    }

    #[test]
    fn apt_parse_removals() {
        let out = "Reading package lists...\nThe following packages will be REMOVED:\n  dnsmasq dnsmasq-base\n  unbound\n0 upgraded, 0 newly installed, 3 to remove\n";
        assert_eq!(
            parse_apt_remove_simulate(out),
            vec!["dnsmasq", "dnsmasq-base", "unbound"]
        );
    }

    #[test]
    fn apt_parse_empty() {
        let out = "Reading package lists...\n0 upgraded, 0 newly installed, 0 to remove\n";
        assert!(parse_apt_remove_simulate(out).is_empty());
    }
}
