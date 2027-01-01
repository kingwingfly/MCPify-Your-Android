# 在手机上运行 MCP 客户端

适用于已经运行 root 版 Prism 服务的 ARM64 手机。用 Termux 直接启动 agy，也可以从 PRoot 里的 Codex 使用同一份工具。手机上无需安装 Rust、桌面 Gateway 或投屏窗口。

```text
agy 或 Codex ── stdio ── phone-mcp-proxy ── 本机 mTLS ── phone-mcpd
                                             127.0.0.1:8765
```

客户端按需启动只读和操作两个进程。`--on-device` 只接受 `127.0.0.1` 上的服务，停用 ADB 转发和桌面预览。手机仍核对配对证书和每次操作的权限。一次性登记需要一台已获管理 ADB 授权的电脑。之后可以关闭无线调试、拔掉 USB、关闭 Prism 的局域网连接。

## 1. 把程序放进 Termux

使用电脑构建的 `prism-termux-0.1.0-aarch64.tar.gz` 和同名 `.sha256`，放到手机的 Download 文件夹。版本升级时换成对应的文件名。若 Termux 尚不能访问下载目录，先运行 [`termux-setup-storage`](https://github.com/termux/termux-tools/blob/master/scripts/termux-setup-storage.in) 并完成系统授权。用 [Termux 的私有主目录](https://github.com/termux/termux-packages/wiki/Termux-execution-environment) 存放程序和配对身份。

以下命令适用于首次安装。先核对可信构建端公布的 SHA-256。随包校验文件还可以检查传输是否完整。

```sh
umask 077
pkg=prism-termux-0.1.0-aarch64.tar.gz
kit="$HOME/.local/share/prism"
mkdir -p "$HOME/.local/share" &&
mkdir -m 700 "$kit" &&
cd "$kit" &&
cp "$HOME/storage/downloads/$pkg" . &&
sha256sum -c "$HOME/storage/downloads/$pkg.sha256" &&
tar -xzf "$pkg" &&
sh setup.sh request
```

默认身份名是 `termux-agy`。需要另一个身份时，在另一个新目录解包，改用 `sh setup.sh request termux-codex`，电脑端也传入同一个名称。私钥只在本目录的 `profile/pki` 生成。下载目录只交换公开的申请和授权文件。不要把 `profile` 放进共享存储、项目或版本库。

## 2. 在电脑提交申请，在手机批准

在 Linux 仓库根目录执行以下命令。需要已安装的 `phone-mcp-ctl` 或本仓库 [Linux 构建](../../README.md#首次安装)。若 ADB 有多个目标，先用 `ANDROID_SERIAL` 选中对应的手机。

```sh
./scripts/pair-termux.sh
```

1. 确认电脑显示的身份名与申请时一致，逐位对照 Termux 和电脑上的完整申请 SHA-384，匹配后在电脑输入 `yes`。
2. 在 Prism Manager 的 **远程访问 → 配对身份 → 待处理请求** 核对同一份申请。选 **仅配对 / Pair only**，批准后再回电脑按回车。
3. 电脑显示 **Grant SHA-384** 后，回到 Termux 执行下行。核对完整授权摘要，匹配才输入 `yes`。

```sh
sh "$HOME/.local/share/prism/setup.sh" install
```

确认安装成功后，可移除 Download 中本次的 `prism-request.json` 和 `prism-grant.json`。上次的授权文件仍在时，电脑脚本会停止，避免覆盖另一份授权。

## 3. 分配权限，再启动 agy

打开 **Manager → 远程访问 → 配对身份 → termux-agy**。仅配对时只读工具列表为空，操作端可能提示 `ACT_UNAVAILABLE`。按用途[授权](../../README.md#给配对身份分配权限)后重连客户端。

| 用途 | 手机设置 |
| --- | --- |
| 总结通知 | 只共享指定会话，无需副屏。要自动记录处理进度，再绑定订阅并开放确认进度 |
| 操作计算器等应用 | 允许控制副屏，选中应用，再单独开放启动、点按等动作。仍用私有副屏和手机气泡 |
| 仅在手机使用 | 桌面查看器保持关闭。无需启动 Linux Gateway |

在 Termux 选择你信任的工作目录。例如新建一个项目。

```sh
mkdir -p "$HOME/phone" &&
cd "$HOME/phone" &&
sh "$HOME/.local/share/prism/setup.sh" project agy &&
agy
```

检查 `/mcp`。应列出 `phone-readonly` 和 `phone-act`，实际工具由手机授权决定。只需只读时，可以在项目配置里仅保留 `phone-readonly`。脚本不会覆盖已有配置。需要合并时用 `sh "$HOME/.local/share/prism/setup.sh" config agy` 打印条目，合并到 [agy 的项目配置](https://antigravity.google/docs/settings/) `.agents/mcp_config.json`。

## 4. 给 PRoot 里的 Codex 使用

以下示例假定已装好名为 `debian` 的发行版和 Codex。在 **Termux** 里准备配置，把程序目录挂到同一绝对路径，再把项目挂到 `/work`。生成配置这一步只做一次。以后启动只需设置 `kit` 并登录。

```sh
kit=$(cd "$HOME/.local/share/prism" && pwd -P)
cd "$HOME/phone" &&
sh "$kit/setup.sh" project codex
proot-distro login --bind "$kit:$kit" --bind "$HOME/phone:/work" debian
```

进入 **Debian** 后运行以下命令。核对项目内容再确认信任，[Codex 的项目配置](https://developers.openai.com/codex/mcp/) 位于 `.codex/config.toml`。

```sh
cd /work && codex
```

如果已有配置，用 `sh "$kit/setup.sh" config codex` 打印并手动合并。若找不到程序，请检查 [PRoot 的目录映射](https://github.com/termux/proot-distro#login)，确保配置中的绝对路径在客体内可执行。仅共享 HOME 可能把它映射到另一个路径。

**共用目录会共用身份、授权范围和副屏归属。** 临时操作批准仍按连接分开。PRoot 里的程序能访问挂进来的凭据。仅对可信环境共享。单独登记可以独立授权和撤销，同一 Termux 应用内的进程仍共用 Android 用户身份。

## 5. 在独立的 Arch chroot 里使用

如果 agy 和 Codex 都装在 chroot 里，可以在 chroot 的普通用户下用同一份 ARM64 工具单独申请身份。按第 1、2 步在该用户的私有目录解包，把申请命令改为 `sh setup.sh request termux-arch`，电脑运行 `./scripts/pair-termux.sh termux-arch`。如果终端看不到 Download，把 `PRISM_TRANSFER` 设为可交换公开申请和授权的目录，或由机主单独转交两个公开文件。私钥留在 chroot 的用户目录。

获批安装后，在 chroot 里执行一次以下命令。两份配置分别保存在项目下的 `.agents` 和 `.codex`。

```sh
mkdir -p "$HOME/phone" &&
cd "$HOME/phone" &&
sh "$HOME/.local/share/prism/termux-arch/setup.sh" project agy &&
sh "$HOME/.local/share/prism/termux-arch/setup.sh" project codex
```

示例中工具解包到了 `~/.local/share/prism/termux-arch`。日常进入项目目录后运行 `agy` 或 `codex`，核对并信任项目，再用 `/mcp` 检查。两个客户端共享这份身份的权限和副屏，原生 Termux 可使用自己的独立配对。

普通 [chroot](https://man7.org/linux/man-pages/man2/chroot.2.html) 改变根目录。同一个用户命名空间下仍然共用数字 UID，配账号时注意避开 [Android 系统 UID](https://android.googlesource.com/platform/system/core/+/refs/heads/main/libcutils/include/private/android_filesystem_config.h)。客户端需要能访问手机的回环网络。

迁移 chroot 用户前，请用候选 UID 分别测试 `127.0.0.1:8765` 和实际使用的局域网服务。两者可能有不同的结果。若普通用户连接 SSH 超时而 `sudo ssh` 能连接，先检查当前 UID、用户组和 TCP 连通性。只有连通后才需要排查 SSH 的主机校验和账号认证。避免使用系统账号的 UID，也不要为了联网直接共用其他应用的 UID，以免影响私有文件的访问范围。

Android 17 的[局域网访问权限](https://developer.android.com/privacy-and-security/local-network-permission)按应用身份管理。手机启用[按 UID 检查局域网访问的规则](https://android.googlesource.com/platform/packages/modules/Connectivity/+/refs/heads/android17-release/bpf/progs/netd.c#379)时，chroot 里自行创建的用户可能没有 `ACCESS_LOCAL_NETWORK`，即使它是从已获许可的 Termux 启动的。Prism Manager 的「局域网连接」决定手机是否接受局域网客户端，不授予 chroot 用户向外建立连接的权限。

### 可选的 Arch 网络身份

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

## 更新和续期

更新工具时先退出引用它的客户端。核对新包后，在原程序目录更新 `phone-mcp-ctl`、`phone-mcp-proxy`、`setup.sh`，保留原有 `profile`。不用再次申请。需要[改名](../../README.md#给已配对身份改名)时使用原目录的 `profile/pki`。手机主人已允许远程续期、当前证书还在[续期窗口](../../README.md#证书续期)时，可以在 Termux 手动执行以下命令，完成后重启客户端。

```sh
kit="$HOME/.local/share/prism"
"$kit/phone-mcp-ctl" --pki-dir "$kit/profile/pki" agent sync
```

## 从 Linux 构建

装好 Rust、Zig、GNU tar 和 binutils 后，在仓库根目录运行。ARM64 供手机使用，x86_64 供模拟器使用。

```sh
rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
cargo install --locked --version 0.25.1 cargo-zigbuild
./scripts/package-termux.sh aarch64
./scripts/package-termux.sh x86_64
```

`target/packages/` 下每种架构各有一份归档和 SHA-256 文件。只需把这两种文件交给手机。电脑配对助手在仓库和 Android 发布包的 `scripts/pair-termux.sh`。使用发布包时请先把 `phone-mcp-ctl` 加到电脑的 `PATH`。首次传输前先检查 Download 里是否已有同名文件。

[Termux packages](../../.github/workflows/termux.yml) 可以手动触发。它在 Linux 构建两个包，以临时身份测试配对和两个端点，成功后上传 Actions 构建产物。工作流仅有仓库读取权限，公开发布需另行安排。
