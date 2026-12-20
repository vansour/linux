use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Debian,
    Rhel,
    Arch,
    Alpine,
    Suse,
    Unknown,
}

impl Family {
    pub fn label(self) -> &'static str {
        match self {
            Family::Debian => "debian",
            Family::Rhel => "rhel",
            Family::Arch => "arch",
            Family::Alpine => "alpine",
            Family::Suse => "suse",
            Family::Unknown => "unknown",
        }
    }

    pub fn from_id(id: &str) -> Family {
        match id {
            "debian" | "ubuntu" | "raspbian" | "linuxmint" | "kali" | "armbian" | "deepin"
            | "uos" | "devuan" => Family::Debian,
            "rhel" | "centos" | "fedora" | "rocky" | "almalinux" | "ol" | "anolis"
            | "openeuler" | "kylin" | "tencentos" => Family::Rhel,
            "arch" | "manjaro" | "endeavouros" | "garuda" => Family::Arch,
            "alpine" => Family::Alpine,
            _ if id.starts_with("opensuse") || id == "sles" || id == "sled" => Family::Suse,
            _ => Family::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Distro {
    pub id: String,
    pub name: String,
    pub version: String,
    pub codename: String,
    pub family: Family,
    pub arch: String,
    pub kernel: String,
    pub hostname: String,
}

/// 与 bash detect_system 一致：优先 /etc/os-release，退而 lsb_release。
pub fn detect() -> Distro {
    let mut id = String::from("unknown");
    let mut name = String::from("Unknown");
    let mut version = String::new();
    let mut codename = String::new();

    if let Some(vars) = parse_os_release("/etc/os-release") {
        id = vars
            .get("ID")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        name = vars
            .get("NAME")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        version = vars.get("VERSION_ID").cloned().unwrap_or_default();
        codename = vars
            .get("VERSION_CODENAME")
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| vars.get("VERSION_CODENAME_OVERRIDE").cloned())
            .unwrap_or_default();
    } else if let Some(v) = lsb_release() {
        id = v.0;
        name = v.1;
        version = v.2;
    }

    let arch = uname("-m");
    let kernel = uname("-r");
    let hostname = uname("-n");

    Distro {
        family: Family::from_id(&id),
        id,
        name,
        version,
        codename,
        arch,
        kernel,
        hostname,
    }
}

pub fn parse_os_release(path: &str) -> Option<HashMap<String, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(parse_os_release_text(&text))
}

pub fn parse_os_release_text(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_string();
        let mut val = v.trim().to_string();
        // 去掉成对的引号，处理 \" 转义
        if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            let inner = &val[1..val.len() - 1];
            val = inner.replace("\\\"", "\"").replace("\\\\", "\\");
        }
        map.insert(key, val);
    }
    map
}

fn lsb_release() -> Option<(String, String, String)> {
    let out = std::process::Command::new("lsb_release")
        .args(["-si", "-sd", "-sr"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut it = s.lines();
    let id = it.next()?.to_lowercase();
    let name = it.next()?.to_string();
    let version = it.next()?.to_string();
    Some((id, name, version))
}

fn uname(flag: &str) -> String {
    std::process::Command::new("uname")
        .arg(flag)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// 系统代号：DISTRO_CODENAME，缺失时 lsb_release -sc。
pub fn debian_codename(d: &Distro) -> Option<String> {
    if !d.codename.is_empty() {
        return Some(d.codename.clone());
    }
    let out = std::process::Command::new("lsb_release")
        .arg("-sc")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// 路径存在性辅助（供探测用）
pub fn exists(p: impl Into<PathBuf>) -> bool {
    p.into().exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_mapping() {
        assert_eq!(Family::from_id("debian"), Family::Debian);
        assert_eq!(Family::from_id("ubuntu"), Family::Debian);
        assert_eq!(Family::from_id("rocky"), Family::Rhel);
        assert_eq!(Family::from_id("opensuse-tumbleweed"), Family::Suse);
        assert_eq!(Family::from_id("nixos"), Family::Unknown);
    }

    #[test]
    fn parse_quoted_values() {
        let text = "NAME=\"Debian GNU/Linux\"\nVERSION_ID=\"13\"\nVERSION_CODENAME=trixie\n# c\n\nID=debian\n";
        let m = parse_os_release_text(text);
        assert_eq!(m.get("NAME").unwrap(), "Debian GNU/Linux");
        assert_eq!(m.get("VERSION_ID").unwrap(), "13");
        assert_eq!(m.get("VERSION_CODENAME").unwrap(), "trixie");
        assert_eq!(m.get("ID").unwrap(), "debian");
    }

    #[test]
    fn parse_escaped_quotes() {
        let m = parse_os_release_text("A=\"x\\\"y\"\n");
        assert_eq!(m.get("A").unwrap(), "x\"y");
    }
}
