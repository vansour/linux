# 更新日志

本项目遵循 [语义化版本](https://semver.org/lang/zh-CN/)。发布标签形如 `v0.0.1`，
推送标签后由 GitHub Actions 自动构建并发布。

## [0.0.1] - 2026-12-21

首个版本。用 Rust 重写原先的 Bash 实现，编译为单个二进制。

### 功能

- 系统信息：概览、CPU / 内存、磁盘与 inode、网络接口
- 系统镜像：Debian 源切换到 AWS CDN，删除前在临时目录沙箱试抓验证
- 网络管理：从运行态生成等价的 systemd-networkd 配置并接管，验证通过后才移除冲突服务
- 网络设置：按带宽与延迟计算 BDP，启用 BBR 与 fq，调整内核网络参数
- DNS 解析：让 systemd-resolved 接管 /etc/resolv.conf，上游固定 Cloudflare + Google
- 时间时区：时区选择（预设、按地区浏览、手动输入）与 systemd-timesyncd 自动校时
- 交换空间：用 zram 替换全部 swap，压缩算法固定 lz4，swappiness 设为 100
- 常用工具：Caddy / Docker / GitHub CLI / nginx 主线版 / Speedtest，均走厂商官方源

### 安全机制

- 破坏性操作先完整预览再确认，只删除明确识别的目标
- 动手前建立文件级或目录级快照，失败时按原样回滚
- 超时看门狗：把自身复制到 `/var/lib/vansour-watchdog` 后由 systemd-run 定时执行，
  限时内未确认则自动回滚
- 卸载预览包含关键包（systemd、openssh-server 等）时整体中止

### 命令行

- `linux update`：从 GitHub Releases 检查并自更新，sha256 校验通过、
  且新二进制能正常运行后才原子替换自身，失败时原文件保持不变

### 系统要求

- **仅支持 Debian 13（trixie）**，其它系统启动即退出且不做任何修改
- 需要 root 与运行中的 systemd
- 需要终端；`stdin` 不是终端时自动改读 `/dev/tty`

### 已知限制

- 二进制依赖构建环境的 glibc（当前为 `GLIBC_2.39`），发布产物在 Debian 13 上构建
- 不支持非 systemd 系统；zram 依赖 systemd-zram-generator

### 修复记录（Rust 移植期间）

- 修复启用 systemd-networkd 时快照目录缺少 `units`，导致模块完全无法执行
- 修复失败路径先清理再回滚、把回滚所需快照删掉的问题
- 修复看门狗二进制被放到 `noexec` 的 `/run` 下而无法执行
- 修复目录快照无法区分「原本为空」与「原本不存在」，回滚后残留生成文件
- 修复本地化环境下 apt 卸载解析失效，导致卸载安全闸 fail-open
- 修复「UTC 时间」实际显示本地时间、`%Z` 被静默丢弃
- 修复 `FileSnapshot` 多次捕获互相覆盖数据文件
- 修复 systemd-resolved 在缺少 `libnss-resolve` 的干净系统上必然失败
- 修复同一模块重复执行时无法识别「已被本工具接管」

[0.0.1]: https://github.com/vansour/linux/releases/tag/v0.0.1
