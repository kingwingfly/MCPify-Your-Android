# Changelog · 更新记录

## Unreleased · 开发中

Prism 尚未发布首个正式版本。以下是当前开发版的主要功能。安装前请检查[构建要求](docs/guide/zh/build.md)，已有开发版设备请先核对[升级边界](HANDOFF.md#升级边界)。

- 非 root 版现可在手机审批、分享消息、接手副屏和管理局域网。升级时用新版部署工具登记 Manager 签名。已在 Android 16 模拟器验证。
- 手机管理多份配对身份。应用策略可以复用，审批、接手和撤销在手机上完成。
- 每个身份使用自己的副屏。手机气泡、画中画和 Linux 投屏可选，关闭投屏窗口保留任务。
- 按会话共享捕获通知，允许多台设备共用进度或单独处理。机主未读数独立计算。
- Linux Gateway 支持 ADB、局域网直连和 SSH 环境。手机本机支持 Termux 代理。
- 新增双语使用指南、离线说明和 GitHub Pages 网站。

The first tagged release is pending. See the [build requirements](docs/guide/en/build.md). Before updating an early development build, review the [upgrade notes](HANDOFF.md#升级边界).

- Non-root phones now support approvals, message sharing, takeover and LAN controls in Manager. Register the Manager signer with the updated deployment tool. Tested on an Android 16 emulator.
- Phone-managed identities with reusable app policies, approvals, takeover and revocation.
- Per-identity virtual displays with optional bubbles, picture-in-picture and a Linux viewer. Closing the viewer leaves the task running.
- Conversation-level notification sharing with shared or independent progress and separate owner unread counts.
- Linux Gateway with ADB, direct LAN and headless SSH support. On-device proxy for Termux.
- Bilingual guides, offline installation notes and a GitHub Pages site.
