use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

pub struct Logger {
    level: AtomicU8,
    file: Mutex<Option<PathBuf>>,
    max_bytes: AtomicU64,
    color: AtomicBool,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn level_code(l: Level) -> u8 {
    match l {
        Level::Debug => 0,
        Level::Info => 1,
        Level::Warn => 2,
        Level::Error => 3,
    }
}

pub fn init(file: PathBuf, debug: bool, color: bool) {
    let max = std::env::var("LOG_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1_048_576);
    let _ = LOGGER.set(Logger {
        level: AtomicU8::new(if debug { 0 } else { 1 }),
        file: Mutex::new(Some(file)),
        max_bytes: AtomicU64::new(max),
        color: AtomicBool::new(color),
    });
}

fn logger() -> &'static Logger {
    LOGGER.get_or_init(|| Logger {
        level: AtomicU8::new(1),
        file: Mutex::new(None),
        max_bytes: AtomicU64::new(1_048_576),
        color: AtomicBool::new(false),
    })
}

pub fn set_level(l: Level) {
    logger().level.store(level_code(l), Ordering::Relaxed);
}

pub fn level() -> Level {
    match logger().level.load(Ordering::Relaxed) {
        0 => Level::Debug,
        2 => Level::Warn,
        3 => Level::Error,
        _ => Level::Info,
    }
}

pub fn set_color(on: bool) {
    logger().color.store(on, Ordering::Relaxed);
}

pub fn color() -> bool {
    logger().color.load(Ordering::Relaxed)
}

fn now_string() -> String {
    // 不引入 chrono：用 libc 的 localtime_r 拼时间戳
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "0000-00-00 00:00:00".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn rotate(path: &PathBuf, max: u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() < max {
        return;
    }
    let mut backup = path.clone().into_os_string();
    backup.push(".1");
    let backup = PathBuf::from(backup);
    if std::fs::rename(path, &backup).is_err() {
        let _ = std::fs::remove_file(path);
    }
}

fn write_file(level: &str, msg: &str) {
    let lg = logger();
    let Ok(guard) = lg.file.lock() else {
        return;
    };
    let Some(path) = guard.as_ref() else {
        return;
    };
    rotate(path, lg.max_bytes.load(Ordering::Relaxed));
    let line = format!("[{}] [{:<5}] {}\n", now_string(), level, msg);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn emit(prefix: &str, color_code: &str, msg: &str, to_stderr: bool) {
    if color() {
        let text = format!("\x1b[{color_code}m{prefix}\x1b[0m {msg}");
        if to_stderr {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
    } else if to_stderr {
        eprintln!("{prefix} {msg}");
    } else {
        println!("{prefix} {msg}");
    }
}

pub fn debug(msg: &str) {
    if level() > Level::Debug {
        return;
    }
    emit("[·]", "2", msg, false);
    write_file("DEBUG", msg);
}

pub fn info(msg: &str) {
    emit("[i]", "36", msg, false);
    write_file("INFO", msg);
}

pub fn ok(msg: &str) {
    emit("[✓]", "32", msg, false);
    write_file("OK", msg);
}

pub fn warn(msg: &str) {
    emit("[!]", "33", msg, true);
    write_file("WARN", msg);
}

pub fn err(msg: &str) {
    emit("[✗]", "1;31", msg, true);
    write_file("ERROR", msg);
}

/// 记录错误并以退出码 1 结束进程。与原版 die 一致。
pub fn die(msg: &str) -> ! {
    err(msg);
    std::process::exit(1);
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::log::debug(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log::info(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_ok {
    ($($arg:tt)*) => { $crate::log::ok(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log::warn(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_err {
    ($($arg:tt)*) => { $crate::log::err(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! die {
    ($($arg:tt)*) => { $crate::log::die(&format!($($arg)*)) };
}
