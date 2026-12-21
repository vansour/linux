use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;

/// 终端能力与读取。替代 bash 版的 ui_read / is_tty / can_open_tty。
///
/// stdin 是终端就读 stdin，否则读 /dev/tty —— curl | sh 场景下 stdin
/// 被解释器占用读脚本，直接 read 会立刻 EOF。
pub fn stdin_is_tty() -> bool {
    unsafe { libc::isatty(0) == 1 }
}

pub fn can_open_tty() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// 读一行，去掉结尾换行。返回 None 表示 EOF 或读失败。
pub fn read_line() -> Option<String> {
    if stdin_is_tty() {
        let stdin = std::io::stdin();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(trim_newline(line)),
            Err(_) => None,
        }
    } else if can_open_tty() {
        // 每次重新打开并丢弃 BufReader，会把上一次预读的后续行一起丢掉；
        // 改成全局缓存，粘多行输入时余下的行还能继续读。
        static TTY: Mutex<Option<BufReader<File>>> = Mutex::new(None);
        let mut guard = TTY.lock().ok()?;
        if guard.is_none() {
            let tty = File::open("/dev/tty").ok()?;
            *guard = Some(BufReader::new(tty));
        }
        let mut line = String::new();
        match guard.as_mut()?.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(trim_newline(line)),
            Err(_) => None,
        }
    } else {
        let stdin = std::io::stdin();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(trim_newline(line)),
            Err(_) => None,
        }
    }
}

fn trim_newline(mut s: String) -> String {
    if s.ends_with('\n') {
        s.pop();
        if s.ends_with('\r') {
            s.pop();
        }
    }
    s
}

/// 终端行数，用于分页。取不到按 24 算，最小 12。
pub fn term_rows() -> usize {
    if let Ok(s) = std::env::var("LINES")
        && let Ok(n) = s.trim().parse::<usize>()
        && n > 0
    {
        return n.max(12);
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_row > 0 {
        return (ws.ws_row as usize).max(12);
    }
    if let Some(rows) = tput_lines() {
        return rows.max(12);
    }
    24
}

fn tput_lines() -> Option<usize> {
    let out = std::process::Command::new("tput")
        .arg("lines")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

pub fn flush() {
    let _ = std::io::stdout().flush();
}
