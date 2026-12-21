# Linux 一键配置脚本

Rust 编写的中文交互式 Linux 初始化 / 配置工具，编译为单个自包含二进制。

**仅支持 Debian 13（trixie）。** 其它发行版或版本启动时会直接退出，不做任何修改。

系统信息 / 系统镜像 / 网络管理 / 网络设置 / DNS 解析 / 时间时区 / 交换空间 / 常用工具八个模块。

## 特性

- **单二进制**：静态链接 libc 之外无运行时依赖，不依赖 whiptail/dialog/python
- **纯中文界面**：菜单与提示一律中文，一项一行，不显示英文说明后缀
- **系统限制**：启动时校验 Debian 13，不匹配即退出；隐藏的 `__rollback` 子命令不受限制，保证看门狗在任何系统上都能回滚
- **模块化**：新增功能 = 新增一个 `src/modules/*.rs`，在静态表里注册一行
- **安全网**：破坏性操作先预览、再验证、后执行；快照 + 看门狗，超时未确认自动回滚

## 安装

从 GitHub Releases 下载并安装（仅支持 Debian 13）：

```bash
curl -fsSL https://raw.githubusercontent.com/vansour/linux/main/install.sh | sudo sh
```

安装脚本会下载最新版本、校验 sha256 后装到 `/usr/local/bin/linux`，
不改动任何系统配置。也可以指定版本或安装目录：

```bash
sudo sh install.sh v0.0.1        # 指定版本
sudo PREFIX=/opt/bin sh install.sh   # 指定安装目录
```

## 构建与运行

```bash
cargo build --release
sudo ./target/release/linux
```

需要终端运行。程序通过 `tty::read_line` 读键盘：stdin 不是终端时自动改读 `/dev/tty`，
因此 `curl ... | sh` 这类场景下交互同样正常。

版本变更见 [CHANGELOG.md](CHANGELOG.md)。

### 命令行选项

| 选项 | 说明 |
| --- | --- |
| `-h, --help` | 帮助 |
| `-l, --list` | 列出已注册模块后退出（不需要终端，可用于 CI 检查） |
| `-d, --debug` | 输出调试日志 |
| `--no-color` | 禁用彩色（也支持 `NO_COLOR=1` 环境变量） |
| `--log FILE` | 指定日志文件，默认 `/var/log/linux.log` |
| `-V, --version` | 显示版本 |

子命令：

| 命令 | 说明 |
| --- | --- |
| `linux update` | 查询 GitHub Releases，有新版则下载、校验 sha256 并替换自身 |

所有操作写入日志文件，方便出问题后回溯。日志超过 1 MiB 自动滚动为
`<文件>.1`（只保留一份历史），可用 `LOG_MAX_BYTES` 环境变量调整。

## 目录结构

```
linux/
├── Cargo.toml                # 工程配置
├── src/
│   ├── main.rs               # 入口：参数解析 → 探测系统 → 主菜单循环
│   ├── cli.rs                # 命令行参数（含隐藏的 __rollback 子命令）
│   ├── log.rs                # 分级日志 / 滚动 / 彩色输出
│   ├── tty.rs                # stdin 与 /dev/tty 双路读取、终端行数
│   ├── ui/
│   │   ├── mod.rs            # 标题、键值行、菜单、确认
│   │   └── width.rs          # CJK 宽字符计算
│   ├── sys/
│   │   ├── distro.rs         # 发行版探测
│   │   ├── exec.rs           # 命令执行抽象（Exec trait）
│   │   ├── fs.rs             # 原子写入 / 权限沿用 / 目录清理
│   │   └── pkg.rs            # 包管理抽象 + 卸载模拟 + 安全闸
│   ├── snapshot.rs           # 文件级快照
│   ├── watchdog.rs           # 超时自动回滚
│   └── modules/
│       ├── mod.rs            # 模块注册表
│       ├── system.rs         # 系统信息
│       ├── mirror.rs         # 系统镜像
│       ├── networkd/         # 网络管理（render.rs 为纯渲染函数）
│       ├── network.rs        # 网络设置（BBR / 内核网络参数）
│       ├── resolved.rs       # DNS 解析
│       ├── time/             # 时间时区（tz.rs / ntp.rs）
│       ├── swap.rs           # 交换空间（zram）
│       └── tools.rs          # 常用工具
```

## 添加一个新功能

### 1. 给已有模块加叶子功能

在模块文件里加一个签名形如 `fn(&Distro)` 的函数，然后加进该模块的子菜单数组：

```rust
fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "系统信息",
        &["系统概览", "CPU 内存"],
        &[overview, resource],
    )
}
```

### 2. 新增一个顶级模块

新建 `src/modules/firewall.rs`，在其中实现 `pub fn menu(id: &'static str, d: &Distro) -> i32`，
然后在 `src/modules/mod.rs` 里声明并加进 `MODULES` 表：

```rust
pub mod firewall;

pub const MODULES: &[Module] = &[
    // ...
    Module {
        id: "firewall",
        title: "防火墙",
        desc: "ufw / firewalld",
        families: DEBIAN,
        handler: firewall::menu,
    },
];
```

主菜单会自动多出这一项。`families` 为空数组等价于所有发行版都显示。

## 开发约定

- 需要 root 的操作，函数开头调 `sys::require_root`
- 外部命令统一经 `Exec` trait 调用，便于测试替换
- 可注入的路径 / 命令用环境变量覆盖（如 `SYSCTL_D`、`NETD_STATE_DIR`）
- 纯渲染与解析逻辑写成纯函数并配单元测试
- 交互一律走 `tty::read_line`，不要直接读 stdin
- 中文字符串参与对齐时用 `ui::width::str_width` 算宽度

## 破坏性操作

涉及删除/覆盖系统文件的模块必须遵循：

1. 操作前完整预览将删除和将写入的内容，并要求确认
2. 有验证手段时先验证再动手，验证失败则一个文件都不动
3. 只删除明确识别的目标，不做无差别清空
4. 动手前建立 `FileSnapshot` 快照并挂上 `Watchdog`，超时未确认自动回滚
