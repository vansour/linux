use std::io::Write;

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
    use std::io::BufRead;

    if stdin_is_tty() {
        let stdin = std::io::stdin();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(trim_newline(line)),
            Err(_) => None,
        }
    } else if can_open_tty() {
        let Ok(tty) = std::fs::File::open("/dev/tty") else {
            return None;
        };
        let mut reader = std::io::BufReader::new(tty);
        let mut line = String::new();
        match reader.read_line(&mut line) {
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
    if let Ok(s) = std::env::var("LINES") {
        if let Ok(n) = s.trim().parse::<usize>() {
            if n > 0 {
                return n.max(12);
            }
        }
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
