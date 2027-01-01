# 获取安装文件

首次安装准备两部分。**Linux 电脑**运行安装和连接工具，**ARM64 手机**运行服务和三个 Android 组件。一般 Linux 发行版可以直接在用户目录运行，无需系统安装包。先看 [Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) 有没有匹配的版本。开发期间若没有发布文件，请走源码构建。

## 路径 A · 在 Linux 上从源码构建

在 **Linux 电脑的同一个 Bash 终端** 分步执行。每步成功后再继续。准备 Git、rustup 和稳定版 Rust、Zig、C/C++ 编译工具、CMake、pkg-config、Python 3.11+、ADB、Podman、OpenSSL、`rsvg-convert` 和 ImageMagick。首次构建会下载工具和 JDK 容器镜像。

### 取代码，准备手机编译工具

```bash
git clone https://github.com/kingwingfly/MCPify-Your-Android.git
cd MCPify-Your-Android
# 为 ARM64 手机添加编译目标和交叉编译工具
rustup target add aarch64-unknown-linux-musl
cargo install --locked --version 0.25.1 cargo-zigbuild
```

### 选择一种电脑端

**命令行或 SSH** 只需以下一条，包含 Gateway 和安装工具。没有桌面也能配对、使用 MCP 和在手机审批。

```bash
./scripts/build-linux.sh
```

**需要图形面板和投屏**时改用下面两行。还需 FFmpeg 开发库、libclang、字体、Wayland 或 X11、xkbcommon 和 Vulkan 驱动。图形组件使用 nightly Rust。

```bash
rustup toolchain install nightly
./scripts/build-linux.sh --with-view
```

### 构建手机端，检查产物

仍在 **电脑的仓库根目录**。这一步只生成文件，尚未连接手机。

```bash
# 编译手机服务
./scripts/build-android.sh
# 生成 Display 和独立 DEX，再生成 Manager 和 Capture
python3 phone-vd-host/build.py
python3 phone-bridge/build.py
# 核对两个版本的 APK 签名、权限、图标和语言
python3 scripts/check-apks.py
# 让这个终端直接找到电脑工具
export PATH="$PWD/target/release:$PATH"
```

**请备份仓库 `.cache/` 中的三组 APK 签名文件，切勿上传。** 以后覆盖更新需要同一签名。继续到本页末尾的「检查并安装」。

## 路径 B · 使用发布压缩包

在 **Linux x86_64 电脑** 的空目录下载同一版本的 `prism-android-*-aarch64.tar.gz` 和下列**一个**电脑包。按该版本的 [INSTALL.md](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/packaging/release/INSTALL.md) 核对签名和校验和后再运行。

| 需求 | 电脑端文件 |
| --- | --- |
| 终端、服务器或 SSH | `phone-mcp-gateway-*-linux-x86_64.tar.gz` |
| 还需要面板和投屏 | `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` |

以下命令将电脑程序和手机安装文件分开解压，保留原目录结构。电脑需要 ADB。桌面包还需要与构建版本兼容的 FFmpeg 和图形库。

```bash
mkdir prism-linux prism-phone
tar -xzf phone-mcp-gateway-*-linux-x86_64*.tar.gz -C prism-linux
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
# 在当前终端启用电脑程序，进入包含手机文件的目录
export PATH="$PWD/prism-linux/usr/bin:$PATH"
cd prism-phone
```

若提示缺少共享库或系统库版本不匹配，可在当前发行版选择路径 A。只需要 MCP 时优先用命令行版。

**Arch Linux 可选**。在 x86_64 电脑使用本地构建时，回到仓库根目录执行 `./scripts/package-linux.sh --arch --with-view`，按末尾打印的 `sudo pacman -U` 命令安装。它包含 systemd 用户服务。手机文件仍需单独准备。

## 检查并安装

在 **Linux 电脑** 运行 `phone-mcp-ctl --help` 和 `phone-mcp-proxy --help`。两者都能显示用法后，保留这个终端和当前目录。新终端需重新设置 `PATH`。

- 手机有 `su` 和开机脚本支持，继续[安装 root 版](root.md)。
- 其他手机先看[非 root 版与 Shizuku](shell.md)的条件。
- 手机已经运行服务，直接[在 Linux 配对](gateway.md)或[准备 Termux 客户端](termux.md)。
