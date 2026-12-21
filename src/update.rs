//! 自更新：从 GitHub Releases 拉取最新版本，校验后替换自身二进制。
//!
//! 替换用「同目录临时文件 + rename」完成：rename 是原子的，正在运行的
//! 旧进程持有旧 inode，不受影响；新进程启动时看到的就是新文件。

use crate::error::Result;
use crate::log;
use crate::sys::have_cmd;
use std::path::{Path, PathBuf};
use std::process::Command;

const REPO: &str = "vansour/linux";
const ASSET_ARCH: &str = "x86_64-unknown-linux-gnu";

pub fn run() -> i32 {
    match update() {
        Ok(()) => 0,
        Err(e) => {
            log::err(&format!("更新失败: {e}"));
            1
        }
    }
}

fn update() -> Result<()> {
    if std::env::consts::ARCH != "x86_64" {
        crate::bail!(
            "当前只发布 x86_64 产物，本机架构是 {}。",
            std::env::consts::ARCH
        );
    }
    for c in ["curl", "sha256sum"] {
        if !have_cmd(c) {
            crate::bail!("缺少命令: {c}");
        }
    }

    // 替换二进制需要写安装目录。提前检查，避免下载完才发现没权限。
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| crate::error::Error::Msg("无法确定安装目录".into()))?;
    if !writable(dir) {
        crate::bail!("没有写入 {} 的权限，请用 sudo 运行。", dir.display());
    }

    let current = env!("CARGO_PKG_VERSION");
    log::info(&format!("当前版本: {current}"));

    let tag = latest_tag()?;
    let latest = tag.trim_start_matches('v');
    log::info(&format!("最新版本: {latest}"));
    if !is_newer(latest, current) {
        log::ok("已经是最新版本，无需更新。");
        return Ok(());
    }

    let asset = asset_name(latest);
    let base = format!("https://github.com/{REPO}/releases/download/{tag}");

    // 临时文件必须与目标同目录：跨文件系统 rename 会失败。
    let tmp = dir.join(format!(".{}.new.{}", file_name(&exe), std::process::id()));
    let guard = TempGuard(tmp.clone());
    let sha_file = dir.join(format!(
        ".{}.sha256.{}",
        file_name(&exe),
        std::process::id()
    ));
    let _sha_guard = TempGuard(sha_file.clone());

    log::info(&format!("下载 {asset} ..."));
    fetch(&format!("{base}/{asset}"), &tmp)?;
    fetch(&format!("{base}/{asset}.sha256"), &sha_file)?;

    verify_sha256(&tmp, &sha_file, &asset)?;
    log::ok("sha256 校验通过");

    // 真正跑一下新二进制：格式不对、依赖缺失都能在这里暴露，
    // 而不是等 rename 之后才发现装了个跑不起来的东西。
    verify_runs(&tmp, latest)?;
    log::ok("新版本可正常执行");

    make_executable(&tmp)?;
    std::fs::rename(&tmp, &exe)?;
    std::mem::forget(guard); // 已经改名，不要让 guard 删掉它
    log::ok(&format!("已更新到 {latest}：{}", exe.display()));
    log::info("当前运行的是旧版本，重新启动后生效。");
    Ok(())
}

/// 静态资源名，例如 linux-0.0.1-x86_64-unknown-linux-gnu。
pub fn asset_name(version: &str) -> String {
    format!("linux-{version}-{ASSET_ARCH}")
}

/// 解析 `v1.2.3` / `1.2` / `1.2.3-rc1` 里的数字段。
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim().trim_start_matches('v');
    let mut it = s.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().unwrap_or("0").parse().ok()?;
    // patch 可能带预发布后缀，取前导数字部分
    let patch = it
        .next()
        .map(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .unwrap_or_default();
    let patch: u64 = if patch.is_empty() {
        0
    } else {
        patch.parse().ok()?
    };
    Some((major, minor, patch))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => latest.trim_start_matches('v') != current.trim_start_matches('v'),
    }
}

fn writable(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let uid = unsafe { libc::geteuid() };
    let Ok(meta) = std::fs::metadata(dir) else {
        return false;
    };
    let mode = meta.permissions().mode();
    // root 不受权限位限制（只读文件系统除外）
    if uid == 0 {
        return true;
    }
    let owner = std::os::unix::fs::MetadataExt::uid(&meta);
    if owner == uid {
        mode & 0o200 != 0
    } else {
        mode & 0o002 != 0
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "linux".to_string())
}

/// 从 releases/latest 的重定向地址取标签。不用 API：未认证时
/// 每小时只有 60 次，重定向法没有这个限制。
fn latest_tag() -> Result<String> {
    let url = format!("https://github.com/{REPO}/releases/latest");
    let out = Command::new("curl")
        .args([
            "-fsSIL",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
            "-o",
            "/dev/null",
            "-w",
            "%{url_effective}",
            &url,
        ])
        .output()?;
    if !out.status.success() {
        crate::bail!("无法查询最新版本（网络不通或仓库未发布版本）");
    }
    let final_url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let Some(pos) = final_url.find("/releases/tag/") else {
        crate::bail!("仓库尚未发布任何版本（{final_url}）");
    };
    let tag = final_url[pos + "/releases/tag/".len()..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if tag.is_empty() {
        crate::bail!("无法从 {final_url} 解析版本标签");
    }
    Ok(tag)
}

fn fetch(url: &str, dest: &Path) -> Result<()> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            "-o",
            &dest.display().to_string(),
            url,
        ])
        .output()?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        crate::bail!("下载失败: {url}: {}", msg.trim());
    }
    Ok(())
}

fn verify_sha256(file: &Path, sha_file: &Path, asset: &str) -> Result<()> {
    let text = std::fs::read_to_string(sha_file)?;
    let expected = text
        .lines()
        .find_map(|l| {
            let mut it = l.split_whitespace();
            let sum = it.next()?;
            let name = it.next()?.trim_start_matches('*');
            (name == asset).then(|| sum.to_string())
        })
        .ok_or_else(|| crate::error::Error::Msg(format!("校验文件中没有 {asset} 的记录")))?;

    let out = Command::new("sha256sum").arg(file).output()?;
    if !out.status.success() {
        crate::bail!("sha256sum 执行失败");
    }
    let actual = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    if actual != expected {
        crate::bail!("sha256 校验失败，文件可能不完整或被篡改");
    }
    Ok(())
}

fn verify_runs(file: &Path, version: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // 临时文件默认 0600，先给可执行位才能试跑
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700))?;
    let out = Command::new(file).arg("--version").output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() || !text.contains(version) {
        crate::bail!(
            "新版本无法正常运行: {}",
            text.lines().next().unwrap_or("(无输出)")
        );
    }
    Ok(())
}

fn make_executable(file: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v0.0.1"), Some((0, 0, 1)));
        assert_eq!(parse_version("1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_version("x"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.0.2", "0.0.1"));
        assert!(is_newer("v0.1.0", "0.0.9"));
        assert!(!is_newer("0.0.1", "0.0.1"));
        assert!(!is_newer("0.0.1", "0.0.2"));
        assert!(is_newer("1.0.0", "0.99.99"));
    }

    #[test]
    fn asset_name_matches_release_layout() {
        assert_eq!(asset_name("0.0.1"), "linux-0.0.1-x86_64-unknown-linux-gnu");
    }
}
