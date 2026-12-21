use std::sync::Mutex;

/// 命令执行的唯一出口。所有外部命令都经由这里，
/// 测试时可换成 RecordingExec 断言命令序列。
pub trait Exec {
    fn run(&self, cmd: &[String]) -> ExecResult;
    fn capture(&self, cmd: &[String]) -> ExecResult;
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecResult {
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

pub struct RealExec;

impl Exec for RealExec {
    fn run(&self, cmd: &[String]) -> ExecResult {
        crate::log::debug(&format!("执行: {}", cmd.join(" ")));
        spawn(cmd)
    }

    fn capture(&self, cmd: &[String]) -> ExecResult {
        crate::log::debug(&format!("执行: {}", cmd.join(" ")));
        spawn(cmd)
    }
}

fn spawn(cmd: &[String]) -> ExecResult {
    let Some((prog, args)) = cmd.split_first() else {
        return ExecResult {
            status: 127,
            stdout: String::new(),
            stderr: "空命令".to_string(),
        };
    };
    // 外部命令一律用 C locale：apt / dnf 的输出被解析器按英文匹配
    // （如 `The following packages will be REMOVED:`），本地化后英文
    // 标记消失会让卸载安全闸 fail-open。
    match std::process::Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .output()
    {
        Ok(o) => ExecResult {
            status: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        },
        Err(e) => ExecResult {
            status: 127,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

/// 测试用：记录所有命令，返回预设结果。
pub struct RecordingExec {
    pub calls: Mutex<Vec<Vec<String>>>,
    pub results: Mutex<Vec<ExecResult>>,
}

impl RecordingExec {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            results: Mutex::new(Vec::new()),
        }
    }

    pub fn push_result(&self, r: ExecResult) {
        if let Ok(mut v) = self.results.lock() {
            v.push(r);
        }
    }
}

impl Default for RecordingExec {
    fn default() -> Self {
        Self::new()
    }
}

impl Exec for RecordingExec {
    fn run(&self, cmd: &[String]) -> ExecResult {
        self.record(cmd)
    }

    fn capture(&self, cmd: &[String]) -> ExecResult {
        self.record(cmd)
    }
}

impl RecordingExec {
    fn record(&self, cmd: &[String]) -> ExecResult {
        if let Ok(mut v) = self.calls.lock() {
            v.push(cmd.to_vec());
        }
        if let Ok(mut r) = self.results.lock()
            && !r.is_empty()
        {
            return r.remove(0);
        }
        ExecResult {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// 便捷构造命令
pub fn cmd<I, S>(parts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    parts.into_iter().map(Into::into).collect()
}

pub fn have_cmd(name: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            use std::os::unix::fs::PermissionsExt;
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return true;
            }
        }
    }
    false
}
