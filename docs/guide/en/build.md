# Get the software

A first installation has two parts. The **Linux computer** runs the setup and connection tools. An **ARM64 phone** runs the service and three Android components. You can run the Linux tools from your home directory without a system package. Check [Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) for a compatible version. If no files are published yet, build from source.

## Option A · Build on Linux

Use **one Bash terminal on Linux**. Check each step before continuing. Install Git, rustup and stable Rust, Zig, a C/C++ toolchain, CMake, pkg-config, Python 3.11+, ADB, Podman, OpenSSL, `rsvg-convert` and ImageMagick. The first build downloads tools and a JDK container image.

### Get the source and cross-compiler

```bash
git clone https://github.com/kingwingfly/MCPify-Your-Android.git
cd MCPify-Your-Android
# Install the ARM64 target and cross-compilation tool for the phone
rustup target add aarch64-unknown-linux-musl
cargo install --locked --version 0.25.1 cargo-zigbuild
```

### Choose one Linux build

**Terminal or SSH** users need only the command below. It builds Gateway and the installer. Pairing, MCP and phone approvals work without a desktop.

```bash
./scripts/build-linux.sh
```

**For the graphical panel and viewer**, use these two commands instead. You will also need FFmpeg development libraries, libclang, fonts, Wayland or X11, xkbcommon and Vulkan drivers. The graphical components use nightly Rust.

```bash
rustup toolchain install nightly
./scripts/build-linux.sh --with-view
```

### Build and check the phone components

Stay in the **repository root on Linux**. These commands create files locally. They do not connect to a phone.

```bash
# Compile the phone service
./scripts/build-android.sh
# Build Display and the standalone DEX, then Manager and Capture
python3 phone-vd-host/build.py
python3 phone-bridge/build.py
# Check signatures, permissions, icons and languages for both APK flavors
python3 scripts/check-apks.py
# Make the Linux tools available in this terminal
export PATH="$PWD/target/release:$PATH"
```

**Back up all three sets of APK signing files under `.cache/` in the repository. Keep them private.** In-place updates require the same signers. Continue to “Check and install” below.

## Option B · Use release archives

In an empty directory on a **Linux x86_64 computer**, download `prism-android-*-aarch64.tar.gz` and **one** matching Linux file. Follow that release’s [INSTALL.en.md](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/packaging/release/INSTALL.en.md) to verify signatures and checksums before running them.

| Use case | Linux file |
| --- | --- |
| Terminal, server or SSH | `phone-mcp-gateway-*-linux-x86_64.tar.gz` |
| Include the panel and viewer | `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` |

Extract the two bundles separately and preserve the directory structure. Install ADB on the computer. The desktop bundle also needs compatible FFmpeg and graphics libraries.

```bash
mkdir prism-linux prism-phone
tar -xzf phone-mcp-gateway-*-linux-x86_64*.tar.gz -C prism-linux
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
# Use the Linux tools in this terminal and enter the Android bundle
export PATH="$PWD/prism-linux/usr/bin:$PATH"
cd prism-phone
```

If a shared library is missing or incompatible, build locally with option A. Use the terminal build if you only need MCP.

**Optional on Arch Linux**. To create a system package on x86_64, run `./scripts/package-linux.sh --arch --with-view` in the repository root and use the printed `sudo pacman -U` command. It includes a systemd user service. Prepare the phone files separately.

## Check and install

On **Linux**, run `phone-mcp-ctl --help` and `phone-mcp-proxy --help`. Once both show usage information, keep the terminal in its current directory. Set `PATH` again for new terminals.

- With `su` and boot script support, [install the root flavor](root.md).
- For other phones, check the requirements for [Android shell and Shizuku](shell.md).
- With the phone service running, [pair Linux](gateway.md) or [prepare a Termux client](termux.md).
