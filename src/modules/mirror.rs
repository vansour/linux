//! 模块: 系统镜像。
//!
//! 只支持 Debian 本体。删除范围严格限定为「URI 路径直接挂在 /debian
//! 或 /debian-security 下」的源文件，第三方源（docker / gh / pgdg）保留。
//! 动真格之前先在临时目录里用 apt 试抓，验证失败一个文件都不动。

use crate::error::Result;
use crate::log;
use crate::modules::system::run_submenu;
use crate::sys::distro::Distro;
use crate::sys::exec::{Exec, RealExec};
use crate::ui;
use crate::watchdog::Watchdog;
use std::io::Write;
use std::path::{Path, PathBuf};

const MIRROR_NAME: &str = "AWS CDN";
const MIRROR_DEB: &str = "http://cdn-aws.deb.debian.org/debian";
const MIRROR_SEC: &str = "http://cdn-aws.deb.debian.org/debian-security";
const DEB_COMPONENTS: &str = "main contrib non-free non-free-firmware";
const MIRROR_WATCHDOG_UNIT: &str = "vansour-mirror-rollback";
const MIRROR_WATCHDOG_DELAY: u64 = 120;

pub fn mirror_state_dir() -> PathBuf {
    std::env::var("MIRROR_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/run/vansour-mirror"))
}

/// 回滚：从快照原样放回被删除的源文件与目标文件。
pub fn rollback_from(dir: &Path) -> crate::error::Result<()> {
    if !dir.is_dir() {
        crate::bail!("快照不存在");
    }
    let manifest = std::fs::read_to_string(dir.join("items"))?;
    let mut items = Vec::new();
    for line in manifest.lines() {
        let mut it = line.splitn(3, '\t');
        if let (Some(_), Some(existed), Some(path)) = (it.next(), it.next(), it.next()) {
            items.push((PathBuf::from(path), existed == "1"));
        }
    }
    crate::snapshot::FileSnapshot::from_parts(dir.to_path_buf(), items).restore()?;
    crate::log::ok("回滚完成。");
    Ok(())
}

pub fn apt_conf_dir() -> PathBuf {
    std::env::var("APT_CONF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/apt"))
}

pub fn keyring() -> PathBuf {
    std::env::var("APT_KEYRING")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/keyrings/debian-archive-keyring.gpg"))
}

pub fn sources_file() -> PathBuf {
    apt_conf_dir().join("sources.list.d/debian.sources")
}

pub fn sources_list() -> PathBuf {
    apt_conf_dir().join("sources.list")
}

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(d, "系统镜像", &["更换镜像源"], &[deb_mirror_switch])
}

/// Git 风格的提交式签名，便于测试里比对
pub fn render_sources(codename: &str) -> String {
    let suites = format!("{codename} {codename}-updates {codename}-backports");
    let sec_suite = format!("{codename}-security");
    let key = keyring();
    let mut s = String::new();
    for (types, uri, suite) in [
        ("deb", MIRROR_DEB, suites.as_str()),
        ("deb-src", MIRROR_DEB, suites.as_str()),
        ("deb", MIRROR_SEC, sec_suite.as_str()),
        ("deb-src", MIRROR_SEC, sec_suite.as_str()),
    ] {
        s.push_str(&format!(
            "Types: {types}\nURIs: {uri}\nSuites: {suite}\nComponents: {DEB_COMPONENTS}\nSigned-By: {}\n\n",
            key.display()
        ));
    }
    // 与 bash 版一致：最后一段也以空行结尾（printf 的最后一个 \n 之后没有额外空行，
    // 但前面三段各有两个 \n，所以整体以单个 \n 结束）。bash 版最后一段是单个 \n。
    s.pop();
    s
}

/// 判断一个文件是不是 Debian 镜像源文件。
/// 只认 URI 路径直接挂在 /debian 或 /debian-security 下。
pub fn is_debian_mirror_file(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines().any(|line| {
        let t = line.trim();
        !t.is_empty() && !t.starts_with('#') && find_debian_uri(t)
    })
}

fn find_debian_uri(line: &str) -> bool {
    // 等价于 ://[^/[:space:]]+/debian(-security)?([/[:space:]]|$)
    let Some(pos) = line.find("://") else {
        return false;
    };
    let rest = &line[pos + 3..];
    let Some(slash) = rest.find('/') else {
        return false;
    };
    let path = &rest[slash..];
    let Some(after) = path.strip_prefix("/debian") else {
        return false;
    };
    let after = after.strip_prefix("-security").unwrap_or(after);
    after.is_empty() || after.starts_with('/') || after.starts_with(char::is_whitespace)
}

/// 列出需要删除的 Debian 镜像源文件。
pub fn list_debian_source_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let list = sources_list();
    if list.exists() {
        let text = std::fs::read_to_string(&list).unwrap_or_default();
        let has_effective = text
            .lines()
            .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
        if !has_effective || is_debian_mirror_file(&list) {
            out.push(list);
        }
    }

    let parts = apt_conf_dir().join("sources.list.d");
    if let Ok(entries) = std::fs::read_dir(&parts) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "list" || x == "sources"))
            .collect();
        files.sort();
        for f in files {
            if is_debian_mirror_file(&f) {
                out.push(f);
            }
        }
    }
    out
}

/// 从现有源文件推断代号。
pub fn infer_codename(files: &[PathBuf]) -> Option<String> {
    for f in files {
        let Ok(text) = std::fs::read_to_string(f) else {
            continue;
        };
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let tokens: Vec<&str> = t.split_whitespace().collect();
            if tokens.first() == Some(&"deb") || tokens.first() == Some(&"deb-src") {
                for i in 1..tokens.len() {
                    if tokens[i].contains("://") {
                        if let Some(suite) = tokens.get(i + 1) {
                            let c = suite
                                .trim_end_matches("-security")
                                .trim_end_matches("-updates")
                                .trim_end_matches("-backports");
                            if !c.is_empty() {
                                return Some(c.to_string());
                            }
                        }
                        break;
                    }
                }
            }
            if t.starts_with("Suites:")
                && let Some(v) = t.split_whitespace().nth(1)
            {
                let c = v
                    .trim_end_matches("-security")
                    .trim_end_matches("-updates")
                    .trim_end_matches("-backports");
                if !c.is_empty() {
                    return Some(c.to_string());
                }
            }
        }
    }
    None
}

/// 沙箱验证：在临时目录里用 apt 试抓候选源。
pub fn validate_sources(exec: &dyn Exec, candidate: &str) -> Result<()> {
    if !candidate.starts_with('/') {
        crate::bail!("内部错误: 待验证的源文件必须用绝对路径");
    }
    crate::sys::require_root()?;
    let tmp = std::env::temp_dir().join(format!("lt-mirror-{}", std::process::id()));
    let parts = tmp.join("parts");
    let lists = tmp.join("lists");
    std::fs::create_dir_all(&parts)?;
    std::fs::create_dir_all(lists.join("partial"))?;
    std::fs::copy(candidate, parts.join("debian.sources"))?;

    let args = vec![
        "apt-get".to_string(),
        "update".to_string(),
        "-o".to_string(),
        "Dir::Etc::sourcelist=-".to_string(),
        "-o".to_string(),
        format!("Dir::Etc::sourceparts={}", parts.display()),
        "-o".to_string(),
        format!("Dir::State::Lists={}", lists.display()),
        "-o".to_string(),
        "APT::Get::List-Cleanup=0".to_string(),
        "-o".to_string(),
        "Acquire::http::Timeout=15".to_string(),
        "-o".to_string(),
        "Acquire::Retries=1".to_string(),
        "--error-on=any".to_string(),
    ];
    let r = exec.run(&args);
    let _ = std::fs::remove_dir_all(&tmp);

    if !r.success() {
        crate::bail!("{}", r.stdout.trim());
    }
    let has_fetch = r
        .stdout
        .lines()
        .any(|l| l.starts_with("Get:") || l.starts_with("Hit:"));
    if !has_fetch {
        crate::bail!("没有任何仓库被实际拉取，无法确认源可用");
    }
    if r.stdout.lines().any(|l| l.starts_with("Err")) {
        crate::bail!("{}", r.stdout.trim());
    }
    Ok(())
}

pub fn deb_mirror_switch(d: &Distro) {
    if d.id != "debian" {
        log::err(&format!("此功能仅支持 Debian，当前系统是 {}。", d.name));
        log::info("衍生版（Ubuntu 等）的仓库结构与 Debian 不同，套用会破坏 apt。");
        return;
    }
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }

    let codename = match crate::sys::distro::debian_codename(d)
        .or_else(|| infer_codename(&list_debian_source_files()))
    {
        Some(c) => c,
        None => {
            log::err("无法确定系统代号（codename），已中止。");
            log::info("可手动确认 /etc/os-release 里的 VERSION_CODENAME。");
            return;
        }
    };

    let victims = list_debian_source_files();
    let target = sources_file();
    let exec = RealExec;
    let mut out = std::io::stdout();

    ui::section(&mut out, "镜像源");
    ui::kv(&mut out, "系统", &format!("{} {}", d.name, d.version));
    ui::kv(&mut out, "代号", &codename);
    ui::kv(&mut out, "镜像源", MIRROR_NAME);
    ui::kv(&mut out, "目标文件", &target.display().to_string());

    ui::section(&mut out, "将要删除");
    if victims.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    } else {
        for f in &victims {
            let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), f.display());
        }
    }
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("未列出的文件（docker / gh / pgdg 等第三方源）一律保留")
    );

    ui::section(&mut out, &format!("将要写入 {}", target.display()));
    let content = render_sources(&codename);
    for line in content.lines() {
        let _ = writeln!(out, "  {line}");
    }

    println!();
    log::warn("此操作不可撤销，且不会备份原文件。");
    if !ui::confirm("确认执行?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    // ---- 先验证 ----
    log::info(&format!("正在沙箱中试抓 {MIRROR_NAME} ..."));
    let candidate = std::env::temp_dir().join(format!("debian.sources.{}", std::process::id()));
    if let Err(e) = std::fs::write(&candidate, &content) {
        log::err(&format!("写入临时文件失败: {e}"));
        return;
    }
    let ver = validate_sources(&exec, &candidate.to_string_lossy());
    if let Err(e) = ver {
        let _ = std::fs::remove_file(&candidate);
        log::err(&format!("新镜像源验证失败，未修改任何文件。\n{e}"));
        log::info("原源配置保持不变，系统仍可正常使用。");
        return;
    }
    log::ok("镜像源可用，验证通过。");

    // ---- 执行 ----
    ui::section(&mut out, "执行变更");
    let snap_dir = mirror_state_dir();
    let mut snap = match crate::snapshot::FileSnapshot::new(&snap_dir) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&candidate);
            log::err(&format!("无法保存现场快照，未做任何修改: {e}"));
            return;
        }
    };
    let mut paths: Vec<&Path> = victims.iter().map(|p| p.as_path()).collect();
    paths.push(target.as_path());
    if let Err(e) = snap.capture(&paths) {
        let _ = std::fs::remove_file(&candidate);
        log::err(&format!("无法保存现场快照，未做任何修改: {e}"));
        return;
    }

    // 看门狗：源写坏后 apt 全废，而用户往往在换源之后才去开新窗口
    // 验证，所以必须有一个不依赖本进程的回滚兜底。
    if !crate::watchdog::systemd_available() {
        let _ = std::fs::remove_file(&candidate);
        let _ = std::fs::remove_dir_all(&snap_dir);
        log::err("systemd 不可用，无法启动自动回滚看门狗，为避免 apt 失联不做任何修改。");
        return;
    }
    let wd = Watchdog::new(
        "mirror",
        MIRROR_WATCHDOG_UNIT,
        MIRROR_WATCHDOG_DELAY,
        &snap_dir,
    );
    if let Err(e) = wd.arm() {
        let _ = std::fs::remove_file(&candidate);
        let _ = std::fs::remove_dir_all(&snap_dir);
        log::err(&format!("{e}，为避免 apt 失联不做任何修改。"));
        return;
    }

    let mut rc = 0;
    for f in &victims {
        match std::fs::remove_file(f) {
            Ok(()) => log::ok(&format!("已删除 {}", f.display())),
            Err(e) => {
                log::err(&format!("删除失败: {} ({e})", f.display()));
                rc = 1;
            }
        }
    }
    let data = std::fs::read(&candidate).unwrap_or_default();
    let _ = std::fs::remove_file(&candidate);
    if let Err(e) = crate::sys::fs::install_keep_mode(&target, &data) {
        log::err(&format!("写入失败: {} ({e})", target.display()));
        rc = 1;
    } else {
        log::ok(&format!("已写入 {}", target.display()));
    }

    if rc != 0 {
        log::err("变更未完全成功，正在还原原源配置...");
        wd.disarm();
        let _ = snap.restore();
        let _ = wd.cleanup();
        return;
    }

    let refreshed = crate::sys::pkg::refresh(&exec, d);
    if refreshed {
        log::ok(&format!("软件源已切换到「{MIRROR_NAME}」。"));
    } else {
        log::warn(&format!(
            "apt-get update 失败，请手动检查 {}",
            target.display()
        ));
    }

    ui::section(&mut out, "确认");
    println!();
    log::warn(&format!(
        "若 {} 秒内没有回来确认，将自动还原为原有源配置。",
        MIRROR_WATCHDOG_DELAY
    ));
    println!();
    if refreshed && ui::confirm("apt 更新是否正常？", true) {
        let _ = wd.confirm();
        let _ = wd.cleanup();
        log::ok("已确认，看门狗已撤销。");
    } else {
        log::info("正在立即回滚（不等看门狗）...");
        wd.disarm();
        if let Err(e) = rollback_from(&snap_dir) {
            log::err(&format!("回滚失败: {e}"));
        }
        let _ = wd.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debian_uri_detection() {
        let dir = std::env::temp_dir().join(format!("lt-mirror-t-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases = [
            ("deb http://deb.debian.org/debian trixie main", true),
            (
                "deb http://cdn-aws.deb.debian.org/debian-security trixie-security main",
                true,
            ),
            (
                "deb https://download.docker.com/linux/debian trixie stable",
                false,
            ),
            ("deb https://cli.github.com/packages stable main", false),
            (
                "Types: deb\nURIs: http://deb.debian.org/debian\nSuites: trixie\n",
                true,
            ),
        ];
        for (i, (content, expected)) in cases.iter().enumerate() {
            let f = dir.join(format!("{i}.list"));
            std::fs::write(&f, content).unwrap();
            assert_eq!(is_debian_mirror_file(&f), *expected, "{content}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn codename_inference() {
        let dir = std::env::temp_dir().join(format!("lt-mirror-c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.list");
        std::fs::write(
            &f,
            "deb http://deb.debian.org/debian bookworm-updates main\n",
        )
        .unwrap();
        assert_eq!(infer_codename(&[f]), Some("bookworm".into()));

        let g = dir.join("b.sources");
        std::fs::write(
            &g,
            "Types: deb\nURIs: http://deb.debian.org/debian\nSuites: trixie-security\n",
        )
        .unwrap();
        assert_eq!(infer_codename(&[g]), Some("trixie".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_has_four_stanzas() {
        let s = render_sources("trixie");
        assert_eq!(s.matches("Types:").count(), 4);
        assert!(s.contains("Suites: trixie trixie-updates trixie-backports"));
        assert!(s.contains("Suites: trixie-security"));
        assert!(!s.ends_with("\n\n"));
    }
}
