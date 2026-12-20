use linux_toolkit::cli::{self, Parsed};
use linux_toolkit::log;
use linux_toolkit::modules;
use linux_toolkit::sys::distro;
use linux_toolkit::tty;
use linux_toolkit::ui;
use linux_toolkit::{APP_NAME, watchdog};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match cli::parse(args) {
        Parsed::Help => {
            print!("{}", cli::USAGE);
            std::process::exit(0);
        }
        Parsed::Version => {
            println!("{} {}", APP_NAME, env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Parsed::Error(msg) => {
            eprintln!("{msg}\n");
            print!("{}", cli::USAGE);
            std::process::exit(2);
        }
        Parsed::Run(o) => o,
    };

    let color = !opts.no_color && std::env::var_os("NO_COLOR").is_none() && stdout_is_tty();
    let debug = opts.debug
        || std::env::var("LOG_LEVEL")
            .map(|v| v == "debug")
            .unwrap_or(false);
    log::init(opts.log_file.clone(), debug, color);

    if let Some(dir) = &opts.rollback {
        std::process::exit(watchdog::run_rollback(dir));
    }

    let d = distro::detect();

    if opts.list {
        list_modules(&d);
        std::process::exit(0);
    }

    if !tty::stdin_is_tty() && !tty::can_open_tty() {
        eprintln!("本脚本为交互式菜单，需要在终端中运行。");
        std::process::exit(1);
    }

    menu_main(&d);
}

fn stdout_is_tty() -> bool {
    unsafe { libc::isatty(1) == 1 }
}

fn list_modules(d: &distro::Distro) {
    println!("{APP_NAME}");
    println!(
        "系统: {} {} ({} / {})",
        d.name,
        d.version,
        d.family.label(),
        d.arch
    );
    let mods = modules::for_distro(d);
    println!("已注册 {} 个模块:", mods.len());
    for (i, m) in mods.iter().enumerate() {
        println!("  {:>2}) {}", i + 1, m.title);
    }
}

fn menu_main(d: &distro::Distro) {
    let mods = modules::for_distro(d);
    loop {
        let mut out = std::io::stdout();
        ui::screen(&mut out, d);
        if mods.is_empty() {
            log::warn("当前没有任何已注册的功能模块。");
            ui::pause("按回车键继续...");
            return;
        }
        let labels: Vec<&str> = mods.iter().map(|m| m.title).collect();
        match ui::menu(&mut out, "主菜单", &labels, "退出脚本") {
            None => {
                ui::clear(&mut out);
                println!("\n{}\n", ui::colored("1;36", "再见 👋"));
                return;
            }
            Some(i) => {
                ui::screen(&mut out, d);
                let m = mods[i];
                let rc = (m.handler)(m.id, d);
                modules::notify_failure(rc, m.title);
            }
        }
    }
}
