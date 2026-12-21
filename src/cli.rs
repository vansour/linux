use std::path::PathBuf;

pub struct Options {
    pub list: bool,
    pub debug: bool,
    pub no_color: bool,
    pub log_file: PathBuf,
    pub rollback: Option<PathBuf>,
    pub update: bool,
}

pub enum Parsed {
    Run(Options),
    Help,
    Version,
    Error(String),
}

pub const DEFAULT_LOG: &str = "/var/log/linux.log";

pub const USAGE: &str = r#"Linux 一键配置脚本

仅支持 Debian 13 (trixie)，其它系统会直接退出且不做任何修改。

用法:
  sudo linux [选项]
  sudo linux update          检查并更新到最新版本

选项:
  -h, --help        显示本帮助
  -l, --list        列出所有已注册的功能模块后退出
  -d, --debug       输出调试日志
      --no-color    禁用彩色输出
      --log FILE    指定日志文件 (默认 /var/log/linux.log)
      -V, --version 显示版本

环境变量:
  NO_COLOR=1        等同于 --no-color
  LOG_LEVEL=debug   等同于 --debug
"#;

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Parsed {
    let mut opts = Options {
        list: false,
        debug: false,
        no_color: false,
        log_file: PathBuf::from(DEFAULT_LOG),
        rollback: None,
        update: false,
    };
    let mut it = args.into_iter();
    let mut first = true;
    while let Some(a) = it.next() {
        if first && a == "__rollback" {
            let Some(dir) = it.next() else {
                return Parsed::Error("__rollback 需要状态目录参数".to_string());
            };
            opts.rollback = Some(PathBuf::from(dir));
            first = false;
            continue;
        }
        if first && a == "update" {
            opts.update = true;
            first = false;
            continue;
        }
        first = false;
        match a.as_str() {
            "-h" | "--help" => return Parsed::Help,
            "-V" | "--version" => return Parsed::Version,
            "-l" | "--list" => opts.list = true,
            "-d" | "--debug" => opts.debug = true,
            "--no-color" => opts.no_color = true,
            "--log" => {
                let Some(path) = it.next() else {
                    return Parsed::Error("选项 --log 需要一个文件路径参数".to_string());
                };
                if path.is_empty() {
                    return Parsed::Error("选项 --log 需要一个文件路径参数".to_string());
                }
                opts.log_file = PathBuf::from(path);
            }
            other => return Parsed::Error(format!("未知参数: {other}")),
        }
    }
    Parsed::Run(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Parsed {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn help_flag() {
        assert!(matches!(p(&["-h"]), Parsed::Help));
        assert!(matches!(p(&["--help"]), Parsed::Help));
    }

    #[test]
    fn list_flag() {
        match p(&["-l"]) {
            Parsed::Run(o) => assert!(o.list),
            _ => panic!(),
        }
    }

    #[test]
    fn log_requires_value() {
        match p(&["--log"]) {
            Parsed::Error(e) => assert!(e.contains("--log")),
            _ => panic!(),
        }
    }

    #[test]
    fn log_path() {
        match p(&["--log", "/tmp/x.log"]) {
            Parsed::Run(o) => assert_eq!(o.log_file, PathBuf::from("/tmp/x.log")),
            _ => panic!(),
        }
    }

    #[test]
    fn unknown_flag() {
        assert!(matches!(p(&["--nope"]), Parsed::Error(_)));
    }

    #[test]
    fn rollback_subcommand() {
        match p(&["__rollback", "/run/x"]) {
            Parsed::Run(o) => assert_eq!(o.rollback, Some(PathBuf::from("/run/x"))),
            _ => panic!(),
        }
    }
}
