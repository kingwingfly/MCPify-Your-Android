# Arch chroot 网络身份

此页适用于[手机本机接入](../guide/zh/termux.md)中的独立 chroot。以下命令从仓库根目录运行。

普通 [chroot](https://man7.org/linux/man-pages/man2/chroot.2.html) 改变根目录。同一个用户命名空间下仍然共用数字 UID，配账号时注意避开 [Android 系统 UID](https://android.googlesource.com/platform/system/core/+/refs/heads/main/libcutils/include/private/android_filesystem_config.h)。客户端需要能访问手机的回环网络。

迁移 chroot 用户前，请用候选 UID 分别测试 `127.0.0.1:8765` 和实际使用的局域网服务。两者可能有不同的结果。若普通用户连接 SSH 超时而 `sudo ssh` 能连接，先检查当前 UID、用户组和 TCP 连通性。只有连通后才需要排查 SSH 的主机校验和账号认证。避免使用系统账号的 UID，也不要为了联网直接共用其他应用的 UID，以免影响私有文件的访问范围。

Android 17 的[局域网访问权限](https://developer.android.com/privacy-and-security/local-network-permission)按应用身份管理。手机启用[按 UID 检查局域网访问的规则](https://android.googlesource.com/platform/packages/modules/Connectivity/+/refs/heads/android17-release/bpf/progs/netd.c#379)时，chroot 里自行创建的用户可能没有 `ACCESS_LOCAL_NETWORK`，即使它是从已获许可的 Termux 启动的。Prism Manager 的「局域网连接」决定手机是否接受局域网客户端，不授予 chroot 用户向外建立连接的权限。

## 可选的 Arch 网络身份

如果手机按应用 UID 限制联网，且确实需要给 root 管理的 Arch chroot 单独分配 UID，可以在 Linux 构建 Prism Arch。原生 Termux 和 PRoot 可跳过此节。

```bash
python3 packaging/termux/build-arch-identity.py --test-emulator
```

去掉 `--test-emulator` 可以只构建和校验签名。产物 `target/packages/prism-arch-identity-0.1.0.apk` 只含清单，声明 `INTERNET` 和 `ACCESS_LOCAL_NETWORK`。它没有可执行代码、桌面入口、后台服务或 MCP 凭据。独立签名材料保存在构建用户的 `~/.local/share/prism/arch-identity/`，请妥善保管。

以下命令适用于 Android 17 的主用户。先把 `SERIAL` 设为目标手机的 ADB 序列号。首次安装前确认手机上没有同名包。

```bash
adb -s "$SERIAL" install --user 0 target/packages/prism-arch-identity-0.1.0.apk
adb -s "$SERIAL" shell pm grant --user 0 io.local.prismarch android.permission.ACCESS_LOCAL_NETWORK
adb -s "$SERIAL" shell cmd package list packages -U --user 0 io.local.prismarch
```

请使用手机实际分配的 UID。先在 chroot 内用该 UID、原主组和原附加组测试回环与局域网。如果两者都超时，用 `adb -s "$SERIAL" shell cmd connectivity get-background-networking-enabled-for-uid "$ARCH_UID"` 检查该 UID。部分系统会拦截没有前台进程的应用。确认受此限制时，可单独为 Prism Arch 设置[电池优化例外](https://developer.android.com/training/monitoring-device-state/doze-standby)，再重测。

```bash
adb -s "$SERIAL" shell cmd deviceidle whitelist +io.local.prismarch
```

两项连通后，确认新 UID 未被 chroot 内的账号或文件占用，退出该用户的所有会话。备份账号信息并记录旧 UID 的文件归属。用 chroot 内的 `usermod -u` 调整用户，保留原组。核对家目录外的归属，排除 Android 共享目录、绑定挂载和其他文件系统。重新登录后用 `id` 核对 UID 和组，再复测网络。

**使用期间请保留 Prism Arch。** 卸载后 Android 可能重新分配数字 UID。升级时仅使用原签名覆盖安装。要移除它，请先将 chroot 用户和文件迁离该 UID，确认没有旧进程或遗留文件后再卸载。日后网络异常，先检查 Android 是否收回了该应用的局域网授权或后台例外。
