//! 看门狗：限时内未确认则自动回滚。
//!
//! 旧 bash 版用 declare -f 把回滚函数拼成脚本，漏带一个依赖函数整条
//! 保护链就失效。这里改为「把自身二进制复制到状态目录再自调用」，
//! 回滚所需的一切都在同一个可执行文件里，编译期即可保证完整。

use crate::error::Result;
use crate::log;
use crate::sys::{fs, have_cmd};
use std::path::{Path, PathBuf};

pub struct Watchdog {
    module_id: String,
    unit: String,
    delay: u64,
    state_dir: PathBuf,
}

impl Watchdog {
    pub fn new(module_id: &str, unit: &str, delay: u64, state_dir: &Path) -> Self {
        Self {
            module_id: module_id.to_string(),
            unit: unit.to_string(),
            delay,
            state_dir: state_dir.to_path_buf(),
        }
    }

    pub fn arm(&self) -> Result<()> {
        fs::ensure_dir(&self.state_dir, 0o700)?;
        let me = std::env::current_exe()?;
        // /run 普遍是 tmpfs 且带 noexec，把副本放进去会导致
        // systemd-run 到点时 exec 直接失败（status=203/EXEC），
        // 看门狗形同虚设。可执行副本必须落在允许执行的目录。
        let bin_dir = rollback_bin_dir();
        fs::ensure_dir(&bin_dir, 0o700)?;
        let copied = bin_dir.join(format!("{}-rollback-bin", file_tag(&self.module_id)));
        std::fs::copy(&me, &copied)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&copied, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(self.state_dir.join("meta"), &self.module_id)?;

        if !have_cmd("systemctl") {
            crate::bail!("缺少 systemctl，无法启动看门狗");
        }
        let timer = format!("{}.timer", self.unit);
        let service = format!("{}.service", self.unit);
        let _ = std::process::Command::new("systemctl")
            .args(["reset-failed", &timer, &service])
            .output();

        let desc = format!("{} 看门狗（超时自动回滚）", self.module_id);
        let out = std::process::Command::new("systemd-run")
            .arg(format!("--unit={}", self.unit))
            .arg(format!("--on-active={}", self.delay))
            .arg(format!("--description={desc}"))
            .arg(&copied)
            .arg("__rollback")
            .arg(&self.state_dir)
            .output()?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&self.state_dir);
            crate::bail!(
                "无法启动看门狗（systemd-run 失败）: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        log::ok(&format!(
            "看门狗已启动：{} 秒内未确认则自动回滚。",
            self.delay
        ));
        Ok(())
    }

    /// 先写确认标记再停 timer，防止两步之间到点导致误回滚。
    pub fn confirm(&self) -> Result<()> {
        fs::ensure_dir(&self.state_dir, 0o700)?;
        std::fs::write(self.state_dir.join("confirmed"), b"1")?;
        self.stop_units();
        Ok(())
    }

    pub fn cleanup(&self) -> Result<()> {
        self.stop_units();
        let _ = std::fs::remove_file(rollback_bin_path(&self.module_id));
        let _ = std::fs::remove_dir_all(&self.state_dir);
        Ok(())
    }

    /// 只停 timer、保留快照目录。失败路径要「先回滚、再清理」，
    /// 直接把 cleanup 放在 rollback 之前会把回滚所需的快照一起删掉。
    pub fn disarm(&self) {
        self.stop_units();
    }

    fn stop_units(&self) {
        let timer = format!("{}.timer", self.unit);
        let service = format!("{}.service", self.unit);
        let _ = std::process::Command::new("systemctl")
            .args(["stop", &timer])
            .output();
        let _ = std::process::Command::new("systemctl")
            .args(["stop", &service])
            .output();
        let _ = std::process::Command::new("systemctl")
            .args(["reset-failed", &timer, &service])
            .output();
    }
}

/// 可执行副本的存放目录：必须在允许 exec 的文件系统上，
/// 且不随重启丢失（回滚可能跨重启）。
fn rollback_bin_dir() -> PathBuf {
    std::env::var("WATCHDOG_BIN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/var/lib/vansour-watchdog"))
}

fn file_tag(module_id: &str) -> String {
    module_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn rollback_bin_path(module_id: &str) -> PathBuf {
    rollback_bin_dir().join(format!("{}-rollback-bin", file_tag(module_id)))
}

/// 回滚子命令入口：读 meta 找模块，确认标记不存在则执行回滚。
pub fn run_rollback(state_dir: &Path) -> i32 {
    let meta = std::fs::read_to_string(state_dir.join("meta")).unwrap_or_default();
    let module_id = meta.trim().to_string();
    let bin = rollback_bin_path(&module_id);

    if state_dir.join("confirmed").exists() {
        println!("已确认，跳过回滚");
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_dir_all(state_dir);
        return 0;
    }
    println!("未在时限内确认，开始自动回滚");
    let ok = crate::modules::rollback(&module_id, state_dir);
    let _ = std::fs::remove_file(&bin);
    let _ = std::fs::remove_dir_all(state_dir);
    if ok { 0 } else { 1 }
}

/// 便捷包装：systemd 不可用时返回错误，由调用方中止操作。
pub fn systemd_available() -> bool {
    Path::new("/run/systemd/system").is_dir() && have_cmd("systemctl") && have_cmd("systemd-run")
}
