# 没有 root，怎样安装

准备一台运行 Android 12 或更高版本的 ARM64 手机和一台可信的 Linux 电脑。**首次安装需要 ADB。** 以后可以在手机上用 Shizuku 启动服务。配好后，审批、应用策略、消息共享、接手和局域网设置都在 Prism Manager 里。

服务以 Android Shell（UID 2000）运行。获得完整 ADB Shell 或同等 Shizuku 权限的工具也可能访问服务文件，只授权给你信任的电脑和应用。当前验证覆盖 Android 16 模拟器，厂商手机的后台限制和气泡支持需要实测。

## 1 · 在电脑检查手机和安装文件

按[获取安装文件](build.md)准备工具。在 **Linux 终端** 进入仓库根目录或解开的 Android 包目录。手机开启 USB 调试，插线并在手机上核对电脑的调试授权。

```bash
# 确认只有目标手机在线，状态为 device
adb devices
# 确认 ADB 命令以 Android Shell 身份运行
adb shell id -u
```

第二条命令应输出 `2000`。如果输出 `0`、显示设备未授权，或手机已有 root 版 Prism，请先停下。两种版本共用包名，不能并存。已有非 root 服务请看下方「更新」。

## 2 · 在电脑安装并初始化

仍在 **Linux 的同一目录**。安装会核对 Manager 的 APK 和签名，三个应用只会有一个启动图标。

```bash
# 安装三个非 root 应用、手机服务和配套的 Android 辅助程序
phone-mcp-ctl deploy --repo-dir . --mode shell
# 仅全新安装执行一次，在手机生成签发和服务端密钥
phone-mcp-ctl agent init --mode shell
```

每条命令成功后再继续。若提示已有密钥，保留原目录，跳过初始化。

## 3 · 让手机上的三个组件互相识别

**手机上**打开 Prism Manager → 设置 → 管理端配对，点「复制配对码」。保持解锁，立即回到 **Linux 终端** 执行下面的命令。配对码留在手机上，不要粘贴或分享。

```bash
# 让手机服务分别识别 Manager、Display 和 Capture
phone-mcp-ctl shell-pair
```

确认 `bridge`、`vdhost`、`capture` 都显示配对成功或保留原配对。如果程序提示剪贴板未清空，请手动清除。**这一步只连接手机组件。电脑上的 AI 客户端还没有获得权限。**

在 Android 应用设置允许 **Prism Manager 发送通知**，用于配对和操作审批。暂时不用为 Capture 开启通知使用权。想在手机上观看副屏时再检查 Display 的通知和气泡设置。

## 4 · 选择一种方式启动服务

### 以后想直接从手机启动

按 [Shizuku 的使用指南](https://shizuku.rikka.app/zh-hans/guide/setup/)用无线调试或 ADB 启动 Shizuku。回到 **手机 Manager → 设置 → Shizuku**，点「授权 Shizuku」，批准后点「启动手机服务」。等总览显示已连接。**手机重启后需重新启动 Shizuku 和手机服务**，通常无需重新配对。

### 只想先用 USB 试试

在 **Linux 终端** 前台启动手机服务。保持这个终端和 ADB 连接，下面的检查另开终端。不要同时用 Shizuku 启动第二份。

```bash
adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode shell serve
```

## 5 · 核对状态，再让客户端配对

在 **Linux 终端** 检查进程、配对和组件连接状态。

```bash
phone-mcp-ctl status --mode shell
```

手机服务运行、三个组件都连接后，按[计算器示例](start.md)在 Manager 核对客户端配对申请。无桌面走[命令行配对](gateway.md)。客户端也在手机上时，使用 [Termux](termux.md) 的 `--mode shell` 步骤。

## 更新和恢复连接

- **覆盖更新**　先结束副屏，保存工作。前台运行的服务用 Ctrl+C 停止。若由 Shizuku 启动，可重启手机并先不启动服务。在电脑用同一签名、同一版本的整套文件重新执行第 2 步的 `deploy`。保留服务数据和密钥，跳过 `agent init`，从第 4 步重启并检查。
- **从旧版升级**　若提示管理端未核验，请用新版电脑工具完整部署一次，单独替换 APK 无法登记签名。签名不匹配时，先核对安装来源。
- **组件重装或配对失效**　仅修复对应组件。例如在手机复制新管理端配对码后，在电脑执行 `phone-mcp-ctl shell-pair --peer bridge`。修复另外两个组件时把 `bridge` 换成 `vdhost` 或 `capture`，无需复制 Manager 的码。
- **审批通知没出现**　检查 Manager 是否已连接和能否发通知。解锁手机，在「远程访问 → 配对身份 → 待审批」查看有效请求。连接中断时，电脑不能替你批准。
