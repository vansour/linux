use crate::error::Result;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// 写文件并沿用目标原有权限（不存在则 0644）。
/// 与 bash 版 install_keep_mode 语义一致。
pub fn install_keep_mode(dest: &Path, data: &[u8]) -> Result<()> {
    let mode = fs::metadata(dest)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = temp_sibling(dest);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all().ok();
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn temp_sibling(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "tmp".into());
    name.push(format!(".tmp.{}", std::process::id()));
    match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

/// 清空目录内容，保留目录本身；keep 指定的路径跳过。
/// 只删一层，与 bash 版 files_clear_dir 一致。
pub fn clear_dir_keep(dir: &Path, keep: Option<&Path>) -> Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for e in entries.flatten() {
        let p = e.path();
        if let Some(k) = keep {
            if p == k {
                continue;
            }
        }
        let _ = fs::remove_file(&p).or_else(|_| fs::remove_dir_all(&p));
    }
    Ok(())
}

/// 递归删除目录内容但保留目录本身（保留属主与权限）。
pub fn clear_dir_tree(dir: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for e in entries.flatten() {
        let p = e.path();
        let _ = fs::remove_file(&p).or_else(|_| fs::remove_dir_all(&p));
    }
    Ok(())
}

/// 原子替换符号链接：先建临时链接再 rename。
pub fn replace_symlink(target: &Path, link: &Path) -> Result<()> {
    if link.is_dir() {
        crate::bail!("{} 是目录，无法替换为符号链接", link.display());
    }
    let mut tmp_name = link
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "tmp".into());
    tmp_name.push(format!(".vansour.{}", std::process::id()));
    let tmp = match link.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(&tmp, link)?;
    Ok(())
}

pub fn ensure_dir(path: &Path, mode: u32) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub fn read_to_string(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

pub fn read_bytes(p: &Path) -> Option<Vec<u8>> {
    fs::read(p).ok()
}
