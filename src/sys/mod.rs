pub mod distro;
pub mod exec;
pub mod fs;
pub mod pkg;

pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// 需要 root 的操作在函数开头调用。与原版 require_root 一致。
pub fn require_root() -> crate::error::Result<()> {
    if is_root() {
        Ok(())
    } else {
        crate::bail!("此操作需要 root 权限，请使用 sudo 重新运行。")
    }
}

pub fn have_cmd(name: &str) -> bool {
    exec::have_cmd(name)
}
