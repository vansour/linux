use crate::sys::distro::Distro;

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = (id, d);
    crate::log::warn("模块尚未实现");
    crate::ui::pause("按回车键继续...");
    1
}

pub fn rollback_from(_dir: &std::path::Path) -> crate::error::Result<()> {
    Ok(())
}
