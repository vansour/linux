pub mod width;

use crate::log;
use crate::sys::distro::Distro;
use crate::tty;
use std::io::Write;

/// 颜色开关。初始化时按 NO_COLOR / --no-color / 是否终端决定，
/// 与 bash 版 core.sh 顶部判断一致。
pub fn use_color() -> bool {
    log::color()
}

pub fn bold(s: &str) -> String {
    colored("1", s)
}

pub fn dim(s: &str) -> String {
    colored("2", s)
}

pub fn colored(code: &str, s: &str) -> String {
    if use_color() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

pub fn clear(out: &mut impl Write) {
    if tty::stdin_is_tty() || tty::can_open_tty() {
        let _ = write!(out, "\x1b[2J\x1b[H");
    } else {
        let _ = writeln!(out);
    }
}

pub fn banner(out: &mut impl Write, d: &Distro) {
    let version = if d.version.is_empty() {
        String::new()
    } else {
        format!(" {}", d.version)
    };
    let line1 = format!(
        "{}{}  |  {}  |  {}",
        d.name,
        version,
        d.arch,
        d.family.label()
    );
    let line2 = if crate::sys::is_root() {
        "权限: root".to_string()
    } else {
        let user = std::env::var("USER").unwrap_or_else(|_| "?".to_string());
        format!("权限: 普通用户 ({user})，部分功能不可用")
    };
    let _ = writeln!(out);
    let _ = writeln!(out, " {}", colored("1;36", crate::APP_NAME));
    let _ = writeln!(out, " {}", dim(&line1));
    let _ = writeln!(out, " {}", dim(&line2));
    let _ = writeln!(out);
}

pub fn title(out: &mut impl Write, text: &str) {
    let _ = writeln!(out, " {}\n", colored("1;34", text));
}

pub fn section(out: &mut impl Write, text: &str) {
    let _ = writeln!(out, "\n{} {}", colored("1;34", "▎"), bold(text));
}

pub fn pad_right(s: &str, target: usize) -> String {
    let w = width::str_width(s);
    if w < target {
        format!("{s}{}", " ".repeat(target - w))
    } else {
        s.to_string()
    }
}

pub fn kv(out: &mut impl Write, k: &str, v: &str) {
    kv_w(out, k, v, 14);
}

pub fn kv_w(out: &mut impl Write, k: &str, v: &str, w: usize) {
    let _ = writeln!(out, "  {} {}", dim(&pad_right(k, w)), v);
}

/// 选项文案支持 "标题|说明"，只渲染 "|" 之前的部分。
fn label_of(item: &str) -> &str {
    item.split('|').next().unwrap_or(item)
}

/// 数字菜单。返回 Some(下标，0 起)，None 表示返回/退出。
pub fn menu(out: &mut impl Write, title_text: &str, items: &[&str], back: &str) -> Option<usize> {
    if items.is_empty() {
        log::warn("菜单无可用选项");
        return None;
    }
    title(out, title_text);
    for (i, it) in items.iter().enumerate() {
        let _ = writeln!(
            out,
            " {}{:>2}) {}",
            colored("1;36", ""),
            i + 1,
            label_of(it)
        );
    }
    let _ = writeln!(out, " {}{:>2}) {}", dim(""), 0, dim(back));
    let _ = writeln!(out);

    loop {
        let _ = write!(
            out,
            "{} {}[0-{}]: ",
            colored("1;33", "请输入选项"),
            dim(""),
            items.len()
        );
        let _ = out.flush();
        match tty::read_line() {
            None => {
                let _ = writeln!(out);
                return None;
            }
            Some(s) => {
                let s = s.trim();
                if s == "0" || s == "q" || s == "Q" {
                    return None;
                }
                if let Ok(n) = s.parse::<usize>()
                    && n >= 1
                    && n <= items.len()
                {
                    return Some(n - 1);
                }
                let _ = writeln!(out, "{}", colored("31", "无效输入，请重新选择。"));
            }
        }
    }
}

pub fn confirm(prompt: &str, default_yes: bool) -> bool {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    loop {
        print!("{} {} ", colored("1;33", prompt), hint);
        let _ = std::io::stdout().flush();
        match tty::read_line() {
            None => {
                println!();
                return false;
            }
            Some(s) => {
                let s = s.trim();
                let v = if s.is_empty() {
                    if default_yes { "y" } else { "n" }
                } else {
                    s
                };
                match v.to_ascii_lowercase().as_str() {
                    "y" | "yes" => return true,
                    "n" | "no" => return false,
                    _ => println!("{}", colored("31", "输入无效，请输入 y 或 n")),
                }
            }
        }
    }
}

/// ask: 返回 Some(输入)，None 表示输入中断（EOF）。
pub fn ask(prompt: &str, default: &str) -> Option<String> {
    if default.is_empty() {
        print!("{}: ", colored("1;36", prompt));
    } else {
        print!("{} [{}]: ", colored("1;36", prompt), default);
    }
    let _ = std::io::stdout().flush();
    match tty::read_line() {
        None => {
            println!();
            None
        }
        Some(s) => {
            let s = s.trim().to_string();
            if s.is_empty() && !default.is_empty() {
                Some(default.to_string())
            } else {
                Some(s)
            }
        }
    }
}

pub fn pause(msg: &str) {
    print!("\n{}", dim(msg));
    let _ = std::io::stdout().flush();
    let _ = tty::read_line();
    println!();
}

/// 清屏 + 横幅，进入一个菜单页。
pub fn screen(out: &mut impl Write, d: &Distro) {
    clear(out);
    banner(out, d);
}
