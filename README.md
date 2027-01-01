<p align="right">简体中文 · <a href="README.en.md">English</a></p>

# Prism 棱镜 · MCPify Your Android

**让 AI 助手使用你的 Android 手机。** 你可以在 Linux 或手机上的 Termux 里交代任务，在手机上决定它能打开哪些应用、做哪些操作、读哪些通知。

[使用指南](https://kingwingfly.github.io/MCPify-Your-Android/) · [第一次使用](docs/guide/zh/start.md) · [下载与构建](docs/guide/zh/build.md) · [常见问题](docs/guide/zh/faq.md)

## 它怎样连接

<p align="center"><img src="artwork/connections.svg" width="580" alt="电脑上的客户端经 Gateway 和 ADB 或局域网连接手机。Termux 客户端可在手机上直连。手机服务统一管理权限、副屏和通知。"></p>

**在电脑上用**，Gateway 向 Codex、agy 等客户端提供 MCP 工具，通过 USB、无线调试或局域网联系手机。图形面板和投屏窗口都可选。

**在手机上用**，Termux 客户端按需启动本地代理，直接连手机服务。配对后可以拔线，不需要电脑常驻。

**两条路径都由手机裁决。** `phone-mcpd` 核对身份和权限。Manager 让你改设置、批请求，Display 显示气泡和画中画，Capture 经授权接收通知。只有 Manager 在桌面显示图标。

[各组件的分工和两种启动方式](docs/guide/zh/overview.md)

## 可以试试这两句话

> 在副屏打开计算器，算一下 7 × 8。先让我看看结果，等我确认后再关。

> 只用已分享的通知，总结项目组今天的结论和待办。注明可能漏掉的时段，不打开聊天应用。

第一项只需要计算器权限。第二项只需要你选中的通知。你可以只用其中一项。

## 你能做什么

- **操作应用**　助手在独立副屏上看界面、点按、滑动和输入，主屏留给你。
- **随时接手**　点开手机气泡查看进度。遇到需要你处理的步骤，可以私密接手，再从通知交还。
- **可选投屏**　在 Linux 上观看或控制副屏。关闭投屏窗口，手机上的任务仍可继续。
- **整理通知**　按应用和会话选取消息，搜索历史或等待新通知。
- **让多个助手分工**　早报和午报可以接着同一份进度读，也可以独立处理。
- **按需授权**　不同用户和设备可以分别配对。常用的应用权限可以保存为策略，重复使用。

## 从哪一步开始

**有无 root 都可以在手机审批、管理应用权限和分享通知。** Root 版通过开机脚本运行。非 root 版通过 ADB 或 Shizuku 启动，重启后需重新启动服务。请只给可信设备和应用授予完整的 Android Shell 权限。

目前是开发版。可在 [Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) 查看发布情况。没有对应安装包时，先[在 Linux 上构建](docs/guide/zh/build.md)。

| 你的环境 | 直接看这里 |
| --- | --- |
| 有 root 的 Android 手机 | [首次安装和更新](docs/guide/zh/root.md) |
| 没有 root | [ADB 与 Shizuku](docs/guide/zh/shell.md) |
| Linux 桌面、服务器或 SSH | [启动 Gateway](docs/guide/zh/gateway.md) · [选择连接方式](docs/guide/zh/network.md) |
| 客户端和服务都在手机上 | [原生 Termux、PRoot 和 chroot](docs/guide/zh/termux.md) |
| 手机已配对 | [配置 Codex、agy、Claude Code、dsh 等客户端](docs/guide/zh/clients.md) |

**第一次推荐用 USB 和计算器。** 安装好手机服务后，在 Prism Gateway 添加设备，核对指纹并在手机上选择「仅配对」。然后只给计算器开放启动、点按、销毁副屏三项操作。导出 MCP 配置，试试上面的第一句话。

[按步骤算出 56 →](docs/guide/zh/start.md)

## 权限和隐私

- **副屏隔离操作，应用数据仍然共用。** 打开聊天应用可能看到该账号的其他会话。只需要摘要时，请仅分享[捕获的通知](docs/guide/zh/inbox.md)。
- **同一配对身份共用权限和副屏。** 需要独立撤权就分别配对。手机可[结束临时授权](docs/guide/zh/permissions.md)，或撤销配对。
- **通知可能不完整。** 正文中仍可能含有姓名等信息。请核实所用 AI 客户端会把工具结果发往哪里。助手的[处理进度](docs/guide/zh/delivery.md)与机主的未读数分开记录。
- **局域网默认关闭。** 可选 USB、无线 ADB 或已授权的局域网直连。本机 Termux 配对后，日常使用可以关掉调试和局域网。

## 兼容性

| 环境 | 验证情况 |
| --- | --- |
| ARM64 Android 17 · root | 真机验证过配对、审批、副屏、气泡和采集 |
| Android 16 · 非 root | 模拟器已验证手机审批、共享消息、副屏接手、投屏和局域网。ARM64 非 root 真机待验证 |
| Linux x86_64 | GNOME Wayland 和无桌面环境已验证。投屏也支持 X11 |
| Termux 与 Linux 客体 | 原生 agy 和 Arch chroot 有真机记录，PRoot 的连接命令做过隔离验证 |
| macOS | 提供构建脚本，本轮只验证 Linux |

气泡和后台运行取决于手机系统。没有气泡时可试[电脑投屏或只用 MCP](docs/guide/zh/displays.md)。部分应用不会公开可验证的输入框。微信副屏可能无法输入文字，必要时请[在手机接手](docs/guide/zh/displays.md)。受保护的窗口会暂停远程画面。

## 进一步了解

[常见问题](docs/guide/zh/faq.md) · [反馈问题](https://github.com/kingwingfly/MCPify-Your-Android/issues) · [更新记录](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/CHANGELOG.md) · [安全报告](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/SECURITY.md) · [参与开发](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/CONTRIBUTING.md) · [MCP 参考](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/docs/reference/mcp.md)
