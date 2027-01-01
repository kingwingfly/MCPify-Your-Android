# 获取安装文件

先看 [GitHub Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) 是否已有适合的版本。没有正式发布包时，用 Linux 从源码构建。以下所有命令都在同一个终端执行。

## 从源码构建

准备 Git、Rust stable 和 rustup、Zig、C/C++ 编译器、Python 3.11+、ADB、Podman、OpenSSL、`rsvg-convert` 和 ImageMagick。首次构建会下载 JDK 21 容器镜像和 D8。桌面版还需 FFmpeg 开发库、pkg-config、libclang、Wayland 或 X11、xkbcommon、Vulkan 驱动及中文字体。只用命令行时可省去 nightly 和 `--with-view`。

```bash
git clone https://github.com/kingwingfly/MCPify-Your-Android.git
cd MCPify-Your-Android
rustup target add aarch64-unknown-linux-musl
rustup toolchain install nightly
cargo install --locked cargo-zigbuild
./scripts/build-linux.sh --with-view
./scripts/build-android.sh
python3 phone-vd-host/build.py
python3 phone-bridge/build.py
python3 scripts/check-apks.py
export PATH="$PWD/target/release:$PATH"
```

保留仓库下 `.cache/` 的三组应用签名文件并在安全位置备份。丢失后重建可能无法覆盖安装。不要上传这些文件。

需要 Arch Linux x86_64 系统包时，运行 `./scripts/package-linux.sh --arch --with-view`，选择 `target/packages/` 里刚生成的 `.pkg.tar.zst` 文件用 `sudo pacman -U` 安装。直接用构建目录时，在前台[启动 Gateway](gateway.md)。

## 使用发布包

选同一版本的 Android ARM64 包和一个 Linux x86_64 包。需要图形界面时选 `desktop.tar.gz` 或 Arch 安装包。按该版本的 `INSTALL.md` 核对发布签名、校验和与文件名。普通压缩包解到新目录，将 Linux 包的 `usr/bin` 放入 `PATH`。

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
```

## 继续安装

在仓库根目录或解开的手机包目录运行 `phone-mcp-ctl --help`。能看到命令列表后，选择 [root](root.md) 或 [非 root](shell.md)。同一台手机只能安装一种。
