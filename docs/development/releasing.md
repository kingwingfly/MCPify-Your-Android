# 制作发布包

维护者可以在 GitHub Actions 手动运行 **Prism release checks**。它会构建 Linux 桌面和命令行包、Arch 包、ARM64 daemon、独立 DEX 和两种架构的 Termux 归档。六个 APK 使用临时签名验证构建、权限和清单，留在临时运行器里。普通 push 不会触发发布。

正式包在已有三套 Android 签名的 Arch Linux x86_64 构建机生成。准备[构建工具](building.md)、`x86_64-unknown-linux-musl`、makepkg、bsdtar、systemd 和 GnuPG。使用干净且已签名的提交，确认本机持有提交签名者的私钥和已备份的原始 APK 签名文件。缺少签名文件时先恢复备份。脚本会重新编译，核对安装布局、签名和版本，将校验清单、分离签名和[中文安装说明](../../packaging/release/INSTALL.md)、[英文安装说明](../../packaging/release/INSTALL.en.md)一起放进 `target/releases/v0.1.0/`。已有目录不会覆盖。

```bash
python3 scripts/release.py build
python3 scripts/release.py verify
```

只有需要上传 GitHub 草稿时才用 `python3 scripts/release.py draft`。需先由维护者确认并推送指向当前提交的签名标签，例如 `v0.1.0`。脚本校验本地和远端标签、产物和清单签名后，用已登录的 `gh` 创建草稿。维护者在 GitHub 核对附件和说明后自行决定何时公开。

## 有意更换 Android 应用签名

root 模式为三个 APK 分别记录签名证书。先通过下面的命令记下 `Approved` 行里原证书的 SHA-384 指纹。以管理组件 `bridge` 为例，另外两个角色名是 `capture` 和 `vdhost`。

```bash
adb shell "su -c '/data/adb/phone_mcpd/bin/phone-mcpd peer-cert --peer bridge'"
```

确认新 APK 来源并完成安装。不同签名通常需要先卸载，应用本地数据和系统授权可能丢失。将旧证书指纹赋给 `PREVIOUS_SIGNER_SHA384`，再用新 APK 的文件摘要批准替换。

```bash
apk=phone-bridge/dist/phone-bridge-root.apk
digest=$(sha384sum "$apk" | cut -d ' ' -f1)
adb shell "su -c '/data/adb/phone_mcpd/bin/phone-mcpd peer-cert --peer bridge --apk-sha384 $digest --replace $PREVIOUS_SIGNER_SHA384'"
```
