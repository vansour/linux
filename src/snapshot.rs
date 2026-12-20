use crate::error::Result;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// 文件级快照：记录每个路径原本是否存在，数据按序号落盘。
/// 与 bash 版 files_snapshot / files_restore 语义一致：
/// 原本存在的按字节放回，原本没有的删除。
pub struct FileSnapshot {
    root: PathBuf,
    items: Vec<(PathBuf, bool)>,
}

impl FileSnapshot {
    pub fn new(root: &Path) -> Result<Self> {
        let _ = fs::remove_dir_all(root);
        fs::create_dir_all(root.join("data"))?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root: root.to_path_buf(),
            items: Vec::new(),
        })
    }

    /// 从已落盘的清单重建（看门狗子进程用）。
    pub fn from_parts(root: PathBuf, items: Vec<(PathBuf, bool)>) -> Self {
        Self { root, items }
    }

    /// 记录一组路径（无论当前是否存在都要记）。
    pub fn capture(&mut self, paths: &[&Path]) -> Result<()> {
        for (i, p) in paths.iter().enumerate() {
            let existed = p.exists() || p.symlink_metadata().is_ok();
            if existed {
                let dst = self.root.join("data").join(i.to_string());
                copy_any(p, &dst)?;
            }
            self.items.push((p.to_path_buf(), existed));
        }
        self.write_manifest()?;
        Ok(())
    }

    fn write_manifest(&self) -> Result<()> {
        let mut s = String::new();
        for (i, (p, existed)) in self.items.iter().enumerate() {
            s.push_str(&format!(
                "{}\t{}\t{}\n",
                i,
                if *existed { 1 } else { 0 },
                p.display()
            ));
        }
        fs::write(self.root.join("items"), s)?;
        Ok(())
    }

    pub fn restore(&self) -> Result<()> {
        if !self.root.is_dir() {
            return Ok(());
        }
        for (i, (p, existed)) in self.items.iter().enumerate() {
            if *existed {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::remove_file(p);
                let src = self.root.join("data").join(i.to_string());
                let _ = copy_any(&src, p);
            } else {
                let _ = fs::remove_file(p);
            }
        }
        Ok(())
    }
}

fn copy_any(src: &Path, dst: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(src) {
        if meta.file_type().is_symlink() {
            let target = fs::read_link(src)?;
            let _ = fs::remove_file(dst);
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(());
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

/// 目录树快照：整体复制目录内容（含符号链接）。
pub fn snapshot_dir(src: &Path, dst: &Path) -> Result<()> {
    let _ = fs::remove_dir_all(dst);
    fs::create_dir_all(dst)?;
    if src.is_dir() {
        copy_tree(src, dst)?;
    }
    Ok(())
}

pub fn restore_dir(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    crate::sys::fs::clear_dir_tree(dst)?;
    copy_tree(src, dst)?;
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(src)?.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&from)?;
            let _ = fs::remove_file(&to);
            let _ = std::os::unix::fs::symlink(target, &to);
        } else if meta.is_dir() {
            fs::create_dir_all(&to)?;
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
            let _ = fs::set_permissions(&to, fs::Permissions::from_mode(meta.permissions().mode()));
        }
    }
    Ok(())
}
