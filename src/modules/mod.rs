pub mod mirror;
pub mod network;
pub mod networkd;
pub mod resolved;
pub mod swap;
pub mod system;
pub mod time;
pub mod tools;

use crate::sys::distro::{Distro, Family};
use std::path::Path;

/// 主菜单条目。顺序即数组顺序 —— 与 bash 版注册顺序一致。
pub struct Module {
    pub id: &'static str,
    pub title: &'static str,
    pub desc: &'static str,
    pub families: &'static [Family],
    pub handler: fn(&'static str, &Distro) -> i32,
}

const ALL: &[Family] = &[
    Family::Debian,
    Family::Rhel,
    Family::Arch,
    Family::Alpine,
    Family::Suse,
    Family::Unknown,
];

const DEBIAN: &[Family] = &[Family::Debian];

pub const MODULES: &[Module] = &[
    Module {
        id: "system",
        title: "系统信息",
        desc: "查看系统状态",
        families: ALL,
        handler: system::menu,
    },
    Module {
        id: "update",
        title: "系统镜像",
        desc: "Debian 镜像源切换",
        families: ALL,
        handler: mirror::menu,
    },
    Module {
        id: "networkd",
        title: "网络管理",
        desc: "启用 systemd-networkd",
        families: ALL,
        handler: networkd::menu,
    },
    Module {
        id: "network",
        title: "网络设置",
        desc: "BBR / 内核网络参数",
        families: ALL,
        handler: network::menu,
    },
    Module {
        id: "resolved",
        title: "DNS 解析",
        desc: "启用 systemd-resolved",
        families: ALL,
        handler: resolved::menu,
    },
    Module {
        id: "time",
        title: "时间时区",
        desc: "时区设置 / NTP 自动校时",
        families: ALL,
        handler: time::menu,
    },
    Module {
        id: "swap",
        title: "交换空间",
        desc: "zram",
        families: ALL,
        handler: swap::menu,
    },
    Module {
        id: "tools",
        title: "常用工具",
        desc: "Docker / gh / nginx / 测速",
        families: DEBIAN,
        handler: tools::menu,
    },
];

pub fn supported(m: &Module, d: &Distro) -> bool {
    m.families.contains(&d.family)
}

pub fn for_distro(d: &Distro) -> Vec<&'static Module> {
    MODULES.iter().filter(|m| supported(m, d)).collect()
}

/// 看门狗回滚调度：模块 id → 回滚函数。
pub fn rollback(module_id: &str, state_dir: &Path) -> bool {
    match module_id {
        "networkd" => networkd::rollback_from(state_dir).is_ok(),
        "resolved" => resolved::rollback_from(state_dir).is_ok(),
        "time-ntp" => time::ntp::rollback_from(state_dir).is_ok(),
        "swap" => swap::rollback_from(state_dir).is_ok(),
        "network" => network::rollback_from(state_dir).is_ok(),
        "mirror" => mirror::rollback_from(state_dir).is_ok(),
        _ => {
            crate::log::err(&format!("未知模块回滚请求: {module_id}"));
            false
        }
    }
}

/// 模块执行后按返回码提示，与 bash 版 registry.sh:109 一致。
pub fn notify_failure(rc: i32, title: &str) {
    if rc != 0 {
        crate::log::warn(&format!("「{title}」执行出错，返回码 {rc}"));
        crate::ui::pause("按回车键继续...");
    }
}
