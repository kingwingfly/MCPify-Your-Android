# 在 root 手机上安装

适用于 ARM64 Android，已通过 Magisk、KernelSU 或 APatch 提供 `su` 和 `service.d`。没有 root 请走 [Shizuku 路线](shell.md)。两种版本共用包名，不能并存。

## 第一次安装

先[取得安装文件](build.md)。在仓库或手机发布包的根目录打开终端。连接一台已授权的 ADB 手机，允许可信电脑使用 `su`。确认 `adb devices` 只有目标手机处于 `device` 状态，再运行后续命令。

```bash
adb devices
phone-mcp-ctl deploy --repo-dir . --mode root --no-restart
phone-mcp-ctl agent init
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
phone-mcp-ctl status --mode root
```

**仅在手机还没有证书时执行 `agent init`。** 签发私钥和服务端私钥在手机生成。默认监听 `127.0.0.1:8765`，保持手机局域网关闭即可通过 USB 使用。

## 在手机核对

打开应用列表中的 **棱镜管理 · Prism Manager**，等总览完成检查。桌面上只有这一个图标。根据用途开启以下功能。

| 想做什么 | 在哪里打开 |
| --- | --- |
| 接收审批 | 允许 Manager 发通知。也可以在「远程访问」查看待处理请求 |
| 手机上看副屏 | 允许 Prism Display 的通知和气泡，在 Manager 打开气泡 |
| 总结通知 | 只给 Prism Capture 通知使用权，然后[添加采集规则](inbox.md) |

建议先保持手机解锁，去[配对并测试计算器](start.md)。后台组件常被系统挂起时，再检查对应组件的电池策略。

## 更新已有手机

保存工作并结束副屏。核对新 APK 与旧版的签名来源，保留手机数据目录、电脑的配对目录及自建签名。用同一构建的 daemon、DEX 和 APK 运行以下命令。

```bash
phone-mcp-ctl deploy --repo-dir . --mode root
phone-mcp-ctl status --mode root
```

服务重启会中断连接和临时授权。重新检查锁屏副屏和局域网状态。再更新电脑 Gateway、重启用户服务并重连客户端。若安装器提示签名冲突，先停下来检查原签名。

## 停用或卸载

暂时停用时，先在 Manager 撤销不需要的身份、关闭局域网，在电脑停止 Gateway。彻底卸载前，先保存需要的数据并在 root 管理工具中停用本项目的 `/data/adb/service.d/90-phone-mcpd.sh` 启动脚本。重启后确认服务停止，再从系统设置卸载 Manager、Capture 和 Display。单独卸载 APK 会留下服务和数据。请自行核对保留的 `/data/adb/phone_mcpd` 目录，删除它会连同密钥和收件箱一起丢失。
