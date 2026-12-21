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
    /// 下一个数据文件序号。必须跨 capture 调用递增，否则第二次
    /// capture 会从 0 重新编号，把第一组快照数据覆盖掉。
    next: usize,
}

impl FileSnapshot {
    pub fn new(root: &Path) -> Result<Self> {
        let _ = fs::remove_dir_all(root);
        fs::create_dir_all(root.join("data"))?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root: root.to_path_buf(),
            items: Vec::new(),
            next: 0,
        })
    }

    /// 从已落盘的清单重建（看门狗子进程用）。
    pub fn from_parts(root: PathBuf, items: Vec<(PathBuf, bool)>) -> Self {
        let next = items.len();
        Self { root, items, next }
    }

    /// 记录一组路径（无论当前是否存在都要记）。
    pub fn capture(&mut self, paths: &[&Path]) -> Result<()> {
        for p in paths {
            let existed = p.exists() || p.symlink_metadata().is_ok();
            let seq = self.next;
            if existed {
                let dst = self.root.join("data").join(seq.to_string());
                copy_any(p, &dst)?;
            }
            self.items.push((p.to_path_buf(), existed));
            self.next += 1;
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
    if let Ok(meta) = fs::symlink_metadata(src)
        && meta.file_type().is_symlink()
    {
        let target = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    fs::copy(src, dst)?;
    Ok(())
}

/// 目录树快照：整体复制目录内容（含符号链接）。
/// 源目录原本是否存在会记在 dst 旁边的 `<dst>.existed` 里 ——
/// 只看 dst 是否为空无法区分「原本是空目录」和「原本没有这个目录」，
/// 回滚时前者要保留目录、后者要把整个目录删掉。
pub fn snapshot_dir(src: &Path, dst: &Path) -> Result<()> {
    let _ = fs::remove_dir_all(dst);
    fs::create_dir_all(dst)?;
    let existed = src.is_dir();
    if existed {
        copy_tree(src, dst)?;
    }
    fs::write(existed_marker(dst), if existed { b"1\n" } else { b"0\n" })?;
    Ok(())
}

/// 回滚目录树快照。源目录原本不存在时删除 dst，否则清空内容后原样放回。
pub fn restore_dir(src: &Path, dst: &Path) -> Result<()> {
    let existed = fs::read_to_string(existed_marker(src))
        .map(|s| s.trim() == "1")
        .unwrap_or(true);
    if !existed {
        let _ = fs::remove_dir_all(dst);
        return Ok(());
    }
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    crate::sys::fs::clear_dir_tree(dst)?;
    copy_tree(src, dst)?;
    Ok(())
}

fn existed_marker(dst: &Path) -> PathBuf {
    let mut name = dst.as_os_str().to_os_string();
    name.push(".existed");
    PathBuf::from(name)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_captures_do_not_overwrite_data() {
        let base = std::env::temp_dir().join(format!("lt-snap-{}", std::process::id()));
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let a = src.join("a");
        let b = src.join("b");
        std::fs::write(&a, b"one").unwrap();
        std::fs::write(&b, b"two").unwrap();

        let root = base.join("snap");
        let mut snap = FileSnapshot::new(&root).unwrap();
        snap.capture(&[a.as_path()]).unwrap();
        snap.capture(&[b.as_path()]).unwrap();

        std::fs::write(&a, b"clobbered").unwrap();
        std::fs::write(&b, b"clobbered").unwrap();
        snap.restore().unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        assert_eq!(std::fs::read(&b).unwrap(), b"two");

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn restore_deletes_paths_that_did_not_exist() {
        let base = std::env::temp_dir().join(format!("lt-snap-d-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let f = base.join("new");
        let mut snap = FileSnapshot::new(&base.join("snap")).unwrap();
        snap.capture(&[f.as_path()]).unwrap();
        std::fs::write(&f, b"x").unwrap();
        snap.restore().unwrap();
        assert!(!f.exists());
        std::fs::remove_dir_all(&base).ok();
    }
}

#[cfg(test)]
mod tests_dir {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("lt-dir-{tag}-{}", std::process::id()))
    }

    #[test]
    fn restores_empty_dir_when_it_existed() {
        let base = tmp("empty");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let snap = base.join("snap");
        snapshot_dir(&src, &snap).unwrap();

        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("generated.conf"), b"x").unwrap();
        restore_dir(&snap, &target).unwrap();
        assert!(target.is_dir(), "原本存在的空目录应保留");
        assert!(!target.join("generated.conf").exists(), "内容应被清空");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn deletes_dir_when_it_did_not_exist() {
        let base = tmp("missing");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let src = base.join("absent");
        let snap = base.join("snap");
        snapshot_dir(&src, &snap).unwrap();

        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("generated.conf"), b"x").unwrap();
        restore_dir(&snap, &target).unwrap();
        assert!(!target.exists(), "原本不存在的目录应被删除");
        std::fs::remove_dir_all(&base).ok();
    }
}
