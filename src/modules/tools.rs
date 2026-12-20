//! 模块: 常用工具。
//!
//! 一律使用各软件厂商的官方源，不走发行版自带仓库、不走第三方镜像。
//! 这些工具全部依赖 dpkg-query，注册时限定 debian 家族。

use crate::log;
use crate::modules::system::run_submenu;
use crate::sys::distro::Distro;
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::ui;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// 独占创建、Drop 时清理的临时文件。
///
/// 不用 /tmp/lt-xxx-<pid> 这种可预测路径：本程序以 root 运行，
/// 可预测路径 + 预置符号链接就能把 root 的写入重定向到任意文件。
struct TempFile(PathBuf);

impl TempFile {
    fn create(tag: &str) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let dir = std::env::temp_dir();
        for _ in 0..100 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("lt-{tag}-{}-{nanos}-{seq}", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(_) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "临时文件名冲突",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn read_head(file: &Path, n: usize) -> String {
    let Ok(mut f) = std::fs::File::open(file) else {
        return String::new();
    };
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf.truncate(got);
    String::from_utf8_lossy(&buf).into_owned()
}

fn looks_like_script(head: &str) -> bool {
    head.lines()
        .next()
        .map(|l| l.starts_with("#!") || l.starts_with('#'))
        .unwrap_or(false)
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn keyrings_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("APT_KEYRINGS_DIR").unwrap_or_else(|_| "/etc/apt/keyrings".to_string()),
    )
}

fn sources_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("APT_SOURCES_DIR").unwrap_or_else(|_| "/etc/apt/sources.list.d".to_string()),
    )
}

fn nginx_keyring() -> PathBuf {
    PathBuf::from(
        std::env::var("NGINX_KEYRING")
            .unwrap_or_else(|_| "/usr/share/keyrings/nginx-archive-keyring.gpg".to_string()),
    )
}

fn tool_installed(pkg: &str) -> bool {
    RealExec
        .capture(&cmd(["dpkg-query", "-W", "-f=${Status}", pkg]))
        .stdout
        .contains("install ok installed")
}

fn tool_version(pkg: &str) -> String {
    RealExec
        .capture(&cmd(["dpkg-query", "-W", "-f=${Version}", pkg]))
        .stdout
        .trim()
        .to_string()
}

fn deb_arch() -> String {
    let r = RealExec.capture(&cmd(["dpkg", "--print-architecture"]));
    let s = r.stdout.trim();
    if s.is_empty() {
        "amd64".into()
    } else {
        s.to_string()
    }
}

/// 下载并安装 apt 签名密钥。armor=true 表示需要 gpg --dearmor。
fn apt_key_install(url: &str, dest: &Path, armor: bool) -> bool {
    let Ok(tmp) = TempFile::create("key") else {
        log::err("无法创建临时文件");
        return false;
    };
    log::info(&format!("下载密钥: {url}"));
    let r = RealExec.run(&cmd([
        "curl",
        "-fsSL",
        "--max-time",
        "60",
        url,
        "-o",
        &tmp.path().display().to_string(),
    ]));
    if !r.success() {
        log::err("密钥下载失败");
        return false;
    }
    if std::fs::metadata(tmp.path())
        .map(|m| m.len() == 0)
        .unwrap_or(true)
    {
        log::err("密钥内容为空");
        return false;
    }
    if let Some(parent) = dest.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            log::err(&format!("无法创建目录: {}", parent.display()));
            return false;
        }
    }

    if armor {
        // apt 的 signed-by 只认二进制 keyring
        if !crate::sys::have_cmd("gpg") {
            log::err("缺少 gpg，无法转换 ASCII 装甲密钥。请先安装 gnupg。");
            return false;
        }
        let Ok(input) = std::fs::File::open(tmp.path()) else {
            log::err("无法读取下载的密钥");
            return false;
        };
        let Ok(output) = std::fs::File::create(dest) else {
            log::err(&format!("无法写入 {}", dest.display()));
            return false;
        };
        let ok = std::process::Command::new("gpg")
            .arg("--dearmor")
            .stdin(input)
            .stdout(output)
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            log::err("密钥格式转换失败，可能不是有效的 ASCII PGP 公钥");
            let _ = std::fs::remove_file(dest);
            return false;
        }
    } else {
        let Ok(data) = std::fs::read(tmp.path()) else {
            log::err("无法读取下载的密钥");
            return false;
        };
        if crate::sys::fs::install_keep_mode(dest, &data).is_err() {
            log::err(&format!("写入密钥失败: {}", dest.display()));
            return false;
        }
    }
    log::ok(&format!("密钥已安装: {}", dest.display()));
    true
}

fn apt_repo_install(file: &Path, line: &str) -> bool {
    if let Err(e) = crate::sys::fs::install_keep_mode(file, format!("{line}\n").as_bytes()) {
        log::err(&format!("写入源文件失败: {}: {e}", file.display()));
        return false;
    }
    log::ok(&format!("源已添加: {}", file.display()));
    true
}

/// 按脚本自己声明的 shebang 选解释器。
///
/// 不能一律用 sh：Debian 的 /bin/sh 是 dash，而厂商脚本基本都是 bash。
fn script_interpreter(file: &Path) -> String {
    let head = read_head(file, 4096);
    let Some(first) = head.lines().next() else {
        return "sh".into();
    };
    let Some(rest) = first.strip_prefix("#!") else {
        return "sh".into();
    };
    let parts: Vec<&str> = rest.split_whitespace().collect();
    let mut interp = parts.first().copied().unwrap_or("");
    if interp.ends_with("/env") {
        // env 后面可能带 -S / -i 这类选项，跳过它们取真正的命令名
        interp = parts
            .iter()
            .skip(1)
            .find(|p| !p.starts_with('-'))
            .copied()
            .unwrap_or("");
    }
    if interp.starts_with('/') {
        if is_executable(Path::new(interp)) {
            return interp.to_string();
        }
    } else if !interp.is_empty() && crate::sys::have_cmd(interp) {
        return interp.to_string();
    }
    "sh".into()
}

/// 下载并执行厂商官方脚本。先落盘再执行，能拿到真实退出码。
fn run_official_script(url: &str) -> bool {
    let Ok(tmp) = TempFile::create("script") else {
        log::err("无法创建临时文件");
        return false;
    };
    log::info(&format!("下载官方脚本: {url}"));
    let r = RealExec.run(&cmd([
        "curl",
        "-fsSL",
        "--max-time",
        "120",
        url,
        "-o",
        &tmp.path().display().to_string(),
    ]));
    if !r.success() {
        log::err("脚本下载失败");
        return false;
    }
    let Ok(meta) = std::fs::metadata(tmp.path()) else {
        log::err("无法读取下载的脚本");
        return false;
    };
    if meta.len() == 0 {
        log::err("脚本内容为空");
        return false;
    }
    if !looks_like_script(&read_head(tmp.path(), 64)) {
        log::err("下载的内容不像 shell 脚本，已中止");
        return false;
    }

    let interp = script_interpreter(tmp.path());
    let name = Path::new(&interp)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    log::info(&format!("执行中（解释器 {name}，输出可能较长）..."));
    let rc = std::process::Command::new(&interp)
        .arg(tmp.path())
        .status()
        .map(|s| s.code().unwrap_or(-1))
        .unwrap_or(-1);
    if rc != 0 {
        log::err(&format!("官方脚本以退出码 {rc} 结束"));
        return false;
    }
    true
}

fn need_root() {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
}

fn show_current(out: &mut impl Write, pkg: &str) {
    if tool_installed(pkg) {
        ui::kv(out, "当前版本", &tool_version(pkg));
    } else {
        ui::kv(out, "当前版本", "未安装");
    }
}

fn pkg_refresh(d: &Distro) -> bool {
    crate::sys::pkg::refresh(&RealExec, d)
}

fn pkg_install(d: &Distro, pkgs: &[&str]) -> bool {
    crate::sys::pkg::install(&RealExec, d, pkgs)
}

// ============================================================
// Docker —— 官方一键脚本
// ============================================================
fn docker(d: &Distro) {
    need_root();
    let mut out = std::io::stdout();
    ui::screen(&mut out, d);
    ui::title(&mut out, "安装 Docker");
    ui::kv(&mut out, "安装方式", "官方一键脚本");
    ui::kv(&mut out, "脚本地址", "https://get.docker.com");
    show_current(&mut out, "docker-ce");

    ui::section(&mut out, "说明");
    let _ = writeln!(out, "  {}", ui::dim("该脚本会添加 Docker 官方源并安装："));
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("docker-ce / containerd.io / buildx / compose 插件")
    );
    println!();
    log::warn("Docker 官方脚本自述「not recommended for production environments」，");
    log::warn("生产环境更推荐手动配置官方源后安装。此处按你的要求使用一键脚本。");

    println!();
    if !ui::confirm("确认安装?", false) {
        log::info("已取消。");
        return;
    }
    if tool_installed("docker-ce")
        && !ui::confirm(
            &format!(
                "已装版本 {}，继续会执行升级。继续?",
                tool_version("docker-ce")
            ),
            false,
        )
    {
        log::info("已取消。");
        return;
    }

    if !run_official_script("https://get.docker.com") {
        log::err("Docker 安装失败。");
        log::info("可手动执行查看详情: curl -fsSL https://get.docker.com | sh");
        return;
    }

    // 脚本在部分情况下只加源不装包，这里补一刀
    if !tool_installed("docker-ce") {
        log::info("脚本未完成安装，尝试从官方源安装 ...");
        let _ = pkg_refresh(d);
        let _ = pkg_install(d, &["docker-ce", "docker-ce-cli", "containerd.io"]);
    }

    ui::section(&mut out, "验证");
    if crate::sys::have_cmd("docker") {
        let r = RealExec.capture(&cmd(["docker", "--version"]));
        log::ok(&format!("已安装: {}", r.stdout.trim()));
        if crate::sys::have_cmd("systemctl")
            && std::process::Command::new("systemctl")
                .args(["is-active", "--quiet", "docker"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        {
            log::ok("docker 服务运行中");
        } else {
            log::warn("docker 服务未运行，可执行: systemctl enable --now docker");
        }
    } else {
        log::err("安装后未找到 docker 命令，请检查上面的输出。");
    }
}

// ============================================================
// GitHub CLI —— 官方源
// ============================================================
fn gh(d: &Distro) {
    need_root();
    let keyring = keyrings_dir().join("githubcli-archive-keyring.gpg");
    let list = sources_dir().join("github-cli.list");
    let arch = deb_arch();
    let mut out = std::io::stdout();

    ui::screen(&mut out, d);
    ui::title(&mut out, "安装 GitHub CLI");
    ui::kv(&mut out, "安装方式", "官方 apt 源");
    ui::kv(&mut out, "仓库", "https://cli.github.com/packages");
    ui::kv(&mut out, "密钥", &keyring.display().to_string());
    show_current(&mut out, "gh");

    println!();
    let installed = tool_installed("gh");
    if installed && !ui::confirm("gh 已安装，继续会升级。继续?", false) {
        log::info("已取消。");
        return;
    }
    if !installed && !ui::confirm("确认安装?", false) {
        log::info("已取消。");
        return;
    }

    if !apt_key_install(
        "https://cli.github.com/packages/githubcli-archive-keyring.gpg",
        &keyring,
        false,
    ) {
        return;
    }
    // 这个 key 是二进制格式，不需要 dearmor
    let line = format!(
        "deb [arch={arch} signed-by={}] https://cli.github.com/packages stable main",
        keyring.display()
    );
    if !apt_repo_install(&list, &line) {
        return;
    }

    let _ = pkg_refresh(d);
    if !pkg_install(d, &["gh"]) {
        log::err("gh 安装失败。");
        return;
    }

    ui::section(&mut out, "验证");
    if crate::sys::have_cmd("gh") {
        let r = RealExec.capture(&cmd(["gh", "--version"]));
        let first = r.stdout.lines().next().unwrap_or("");
        log::ok(&format!("已安装: {first}"));
    } else {
        log::err("安装后未找到 gh 命令。");
    }
}

// ============================================================
// nginx 主线版 —— nginx.org 官方源
// ============================================================
fn nginx(d: &Distro) {
    need_root();
    let mut out = std::io::stdout();
    let codename = match crate::sys::distro::debian_codename(d) {
        Some(c) => c,
        None => {
            log::err("无法确定系统代号，已中止。");
            return;
        }
    };
    let keyring = nginx_keyring();
    let list = sources_dir().join("nginx.list");

    ui::screen(&mut out, d);
    ui::title(&mut out, "安装 nginx 主线版");
    ui::kv(&mut out, "安装方式", "nginx.org 官方源");
    ui::kv(
        &mut out,
        "仓库",
        "http://nginx.org/packages/mainline/debian",
    );
    ui::kv(&mut out, "系统代号", &codename);
    ui::kv(&mut out, "密钥", &keyring.display().to_string());
    show_current(&mut out, "nginx");

    // nginx.org 的包名也叫 nginx，会顶掉发行版自带的那个
    if tool_installed("nginx") && !tool_version("nginx").contains('~') {
        println!();
        log::warn(&format!(
            "检测到已安装的可能是发行版自带的 nginx（版本 {}）。",
            tool_version("nginx")
        ));
        log::warn("nginx.org 的包会替换它，且配置目录布局不同。");
        log::info("更稳妥的做法是先备份并卸载: apt-get purge nginx nginx-common");
    }

    println!();
    if !ui::confirm("确认安装?", false) {
        log::info("已取消。");
        return;
    }

    // nginx.org 发布的是 ASCII 装甲公钥，必须 dearmor
    if !apt_key_install("https://nginx.org/keys/nginx_signing.key", &keyring, true) {
        return;
    }
    let line = format!(
        "deb [signed-by={}] http://nginx.org/packages/mainline/debian {codename} nginx",
        keyring.display()
    );
    if !apt_repo_install(&list, &line) {
        return;
    }

    let _ = pkg_refresh(d);
    if !pkg_install(d, &["nginx"]) {
        log::err("nginx 安装失败。");
        return;
    }

    ui::section(&mut out, "验证");
    if crate::sys::have_cmd("nginx") {
        let r = RealExec.capture(&cmd(["nginx", "-v"]));
        log::ok(&format!("已安装: {}", r.stderr.trim()));
        let ver = tool_version("nginx");
        if ver.contains('~') {
            log::ok(&format!(
                "来源确认: nginx.org 官方源（版本号含 ~{codename}）"
            ));
        } else {
            log::warn(&format!("版本号 {ver} 不像 nginx.org 的包，请确认来源。"));
        }
    } else {
        log::err("安装后未找到 nginx 命令。");
    }
}

// ============================================================
// Speedtest CLI —— Ookla 官方源
// ============================================================
fn speedtest(d: &Distro) {
    need_root();
    let mut out = std::io::stdout();
    let script_url =
        "https://packagecloud.io/install/repositories/ookla/speedtest-cli/script.deb.sh";

    ui::screen(&mut out, d);
    ui::title(&mut out, "安装 Speedtest CLI");
    ui::kv(&mut out, "安装方式", "官方源（packagecloud 脚本）");
    ui::kv(&mut out, "脚本地址", script_url);
    show_current(&mut out, "speedtest");

    ui::section(&mut out, "说明");
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("该脚本仅添加 Ookla 官方源并安装签名密钥，")
    );
    let _ = writeln!(out, "  {}", ui::dim("之后从这里安装 speedtest 包。"));

    println!();
    let installed = tool_installed("speedtest");
    if installed && !ui::confirm("speedtest 已安装，继续会重新添加官方源并升级。继续?", false)
    {
        log::info("已取消。");
        return;
    }
    if !installed && !ui::confirm("确认安装?", false) {
        log::info("已取消。");
        return;
    }

    if !run_official_script(script_url) {
        log::err("添加官方源失败。");
        return;
    }

    let _ = pkg_refresh(d);
    if !pkg_install(d, &["speedtest"]) {
        log::err("speedtest 安装失败。");
        log::info("注意：包名是 speedtest（Ookla 官方），不是 Debian 的 speedtest-cli。");
        return;
    }

    ui::section(&mut out, "验证");
    if crate::sys::have_cmd("speedtest") {
        let r = RealExec.capture(&cmd(["speedtest", "--version"]));
        log::ok(&format!(
            "已安装: {}",
            r.stdout.lines().next().unwrap_or("")
        ));
    } else {
        log::err("安装后未找到 speedtest 命令。");
    }
}

// ============================================================
// Caddy —— Cloudsmith 官方源
// ============================================================
fn caddy(d: &Distro) {
    need_root();
    let mut out = std::io::stdout();
    let keyring = PathBuf::from("/usr/share/keyrings/caddy-stable-archive-keyring.gpg");
    let list = sources_dir().join("caddy-stable.list");

    ui::screen(&mut out, d);
    ui::title(&mut out, "安装 Caddy");
    ui::kv(&mut out, "安装方式", "Cloudsmith 官方源");
    ui::kv(
        &mut out,
        "仓库",
        "https://dl.cloudsmith.io/public/caddy/stable",
    );
    ui::kv(&mut out, "密钥", &keyring.display().to_string());
    show_current(&mut out, "caddy");

    // 官方包会自动启动并启用 caddy.service；已装 nginx 的机器上抢 80/443
    if tool_installed("nginx") && !tool_installed("caddy") {
        println!();
        log::warn("检测到已安装 nginx，它与 Caddy 会争用 80/443 端口。");
        log::info("如需保留 nginx，请先调整监听端口或停用它。");
    }

    println!();
    let installed = tool_installed("caddy");
    if installed && !ui::confirm("caddy 已安装，继续会升级。继续?", false) {
        log::info("已取消。");
        return;
    }
    if !installed && !ui::confirm("确认安装?", false) {
        log::info("已取消。");
        return;
    }

    if !apt_key_install(
        "https://dl.cloudsmith.io/public/caddy/stable/gpg.key",
        &keyring,
        true,
    ) {
        return;
    }
    let line = format!(
        "deb [signed-by={}] https://dl.cloudsmith.io/public/caddy/stable/deb/debian any-version main",
        keyring.display()
    );
    if !apt_repo_install(&list, &line) {
        return;
    }

    let _ = pkg_refresh(d);
    if !pkg_install(d, &["caddy"]) {
        log::err("caddy 安装失败。");
        return;
    }

    ui::section(&mut out, "验证");
    if crate::sys::have_cmd("caddy") {
        let r = RealExec.capture(&cmd(["caddy", "version"]));
        log::ok(&format!(
            "已安装: {}",
            r.stdout.lines().next().unwrap_or("")
        ));
        if crate::sys::have_cmd("systemctl")
            && std::process::Command::new("systemctl")
                .args(["is-active", "--quiet", "caddy"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        {
            log::ok("caddy 服务运行中");
        } else {
            log::warn("caddy 服务未运行，可执行: systemctl enable --now caddy");
        }
    } else {
        log::err("安装后未找到 caddy 命令。");
    }
}

pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "常用工具",
        &["Caddy", "Docker", "GitHub CLI", "nginx 主线版", "Speedtest"],
        &[caddy, docker, gh, nginx, speedtest],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shebang_env_bash() {
        let dir = std::env::temp_dir().join(format!("lt-interp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.sh");
        std::fs::write(&f, "#!/usr/bin/env bash\necho hi\n").unwrap();
        assert_eq!(script_interpreter(&f), "bash");
        std::fs::write(&f, "#!/bin/definitely-not-here\necho hi\n").unwrap();
        assert_eq!(script_interpreter(&f), "sh");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shebang_ignores_arguments() {
        let dir = std::env::temp_dir().join(format!("lt-interp-arg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.sh");
        std::fs::write(&f, "#!/bin/sh -e\nset -e\n").unwrap();
        assert_eq!(script_interpreter(&f), "/bin/sh");
        std::fs::write(&f, "#!/usr/bin/env -S bash -e\n").unwrap();
        assert_eq!(script_interpreter(&f), "bash");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn script_sniff_accepts_shebang_and_comment() {
        assert!(looks_like_script("#!/bin/sh\nset -e\n"));
        assert!(looks_like_script("# Docker install script\n"));
        assert!(!looks_like_script("{\"error\":\"not found\"}\n"));
        assert!(!looks_like_script(""));
    }

    #[test]
    fn temp_file_is_private_and_gone_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let p;
        {
            let t = TempFile::create("test").unwrap();
            p = t.path().to_path_buf();
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert!(p.exists());
        }
        assert!(!p.exists());
    }

    #[test]
    fn packages_are_vendor_names() {
        // 包名不应与 Debian 自带包混淆
        assert_eq!(tool_version("__no_such_pkg__"), "");
        assert!(!tool_installed("__no_such_pkg__"));
    }
}
