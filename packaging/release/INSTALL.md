# 安装 Prism

[English installation guide](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/packaging/release/INSTALL.en.md)

在 **Linux 电脑** 的新目录操作。先核对版本和发布签名。在同一目录下载 `SHA256SUMS`、`SHA256SUMS.asc` 和所需的文件。用自己信任的维护者公钥核对签名和指纹，再检查下载的每个文件都显示 `OK`。清单里的 `manifest.json` 记录了构建提交、文件长度和三款 Android 应用的签名证书摘要。

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

## 电脑

从下表选一个 Linux x86_64 包。命令示例按全新下载目录编写，同一类包只放一个版本。

| 文件 | 用途 |
| --- | --- |
| `phone-mcp-gateway-*-linux-x86_64.tar.gz` | Gateway 和命令行，适合 SSH 或没有图形桌面的环境 |
| `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` | 另含 GPUI 面板和投屏。需系统提供兼容的 FFmpeg、Wayland 或 X11 依赖 |
| `phone-mcp-gateway-*.pkg.tar.zst` | Arch Linux 桌面包，可在下载目录运行 `sudo pacman -U ./phone-mcp-gateway-*.pkg.tar.zst` |

普通 Linux 压缩包在下载目录解压，让当前终端能运行电脑工具。系统包用户跳过这一步。

```bash
mkdir prism-linux
tar -xzf phone-mcp-gateway-*-linux-x86_64*.tar.gz -C prism-linux
export PATH="$PWD/prism-linux/usr/bin:$PATH"
```

## Android 手机

`prism-android-*-aarch64.tar.gz` 包含 ARM64 daemon、独立 DEX、启动脚本、配对助手和三个应用各自的 root 与非 root 版。两个版本使用相同包名，选择一种安装。首次部署需要一台已授权的 ADB 设备。

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
adb devices
```

在上一步的 Linux 终端确认只有目标手机显示 `device`。打开解压目录的 `README.md` 查看架构和使用指南。首次安装和升级都只选一条路径。

- **没有 root**　检查 `adb shell id -u` 返回 `2000`。按包内 `docs/guide/zh/shell.md` 安装并配对三个组件，通过 Shizuku 或 ADB 启动。
- **有 root**　确认 `su` 和 `service.d` 可用，按包内 `docs/guide/zh/root.md` 安装或更新。

已有安装保留密钥，跳过初始化。两种模式都由 Manager 提供审批。服务连通后可以[试用计算器](https://kingwingfly.github.io/MCPify-Your-Android/start.html)。

## 手机本地的 agy 和 Codex

手机服务已运行时，下载 `prism-termux-*-aarch64.tar.gz` 和对应的 `.sha256`，按 Android 包里的 `docs/guide/zh/termux.md` 在 Termux 或独立 chroot 内安装。非 root 服务在电脑提交申请时需用 `./scripts/pair-termux.sh --mode shell`。x86_64 版本供模拟器使用。本机接入无需桌面 Gateway、投屏和局域网监听。私钥留在客户端自己的私有目录。
