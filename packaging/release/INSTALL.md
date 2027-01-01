# 安装 Prism

[English installation guide](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/packaging/release/INSTALL.en.md)

先核对版本和发布签名。在同一目录下载 `SHA256SUMS`、`SHA256SUMS.asc` 和所需的文件。用自己信任的维护者公钥核对签名和指纹，再检查下载的每个文件都显示 `OK`。清单里的 `manifest.json` 记录了构建提交、文件长度和三款 Android 应用的签名证书摘要。

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

## 电脑

从下表选一个 Linux x86_64 包。命令示例按全新下载目录编写，同一类包只放一个版本。

| 文件 | 用途 |
| --- | --- |
| `phone-mcp-gateway-*.pkg.tar.zst` | Arch Linux 的完整安装包。运行 `sudo pacman -U ./phone-mcp-gateway-*.pkg.tar.zst` |
| `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` | Gateway、命令行、GPUI 面板和投屏。需系统提供 FFmpeg、Wayland 或 X11 的依赖 |
| `phone-mcp-gateway-*-linux-x86_64.tar.gz` | Gateway 和命令行，适合 SSH 或没有图形桌面的环境 |

压缩包可解到新目录，将解压出的 `usr/bin` 加到 `PATH`。需要常驻服务时按系统习惯安装包里的 `usr/` 目录。已有配对升级后重启对应用户的 Gateway 和 MCP 客户端即可。

## Android 手机

`prism-android-*-aarch64.tar.gz` 包含 ARM64 daemon、独立 DEX、启动脚本、配对助手和三个应用各自的 root 与非 root 版。两个版本使用相同包名，选择一种安装。首次部署需要一台已授权的 ADB 设备。

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
adb devices
```

全新 root 设备确认可以运行 `su` 后执行以下命令。已有配对请跳过此段，按包内 `docs/guide/zh/root.md` 更新。

```bash
phone-mcp-ctl deploy --repo-dir . --mode root --no-restart
phone-mcp-ctl agent init
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
phone-mcp-ctl status --mode root
```

非 root 设备先核对 `adb shell id -u` 返回 `2000`，按包内 `docs/guide/zh/shell.md` 操作，部署使用 `phone-mcp-ctl deploy --repo-dir . --mode shell`。离线指南入口在 `README.md`，也可以在线[试用计算器](https://kingwingfly.github.io/MCPify-Your-Android/start.html)。

## 手机本地的 agy 和 Codex

手机已经运行 root 服务时，下载 `prism-termux-*-aarch64.tar.gz` 和对应的 `.sha256`，按 Android 包里的 `docs/guide/zh/termux.md` 在 Termux 或独立 chroot 内安装。x86_64 版本供模拟器使用。本机接入无需桌面 Gateway、投屏和局域网监听。私钥留在客户端自己的私有目录。
