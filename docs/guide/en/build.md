# Get the software

Check [GitHub Releases](https://github.com/kingwingfly/MCPify-Your-Android/releases) for a matching release. If none is available, build from source on Linux. Keep the following commands in the same terminal.

## Build from source

Install Git, stable Rust with rustup, Zig, a C/C++ toolchain, Python 3.11+, ADB, Podman, OpenSSL, `rsvg-convert` and ImageMagick. The first build downloads a JDK 21 container and D8. The desktop also needs FFmpeg development files, pkg-config, libclang, Wayland or X11, xkbcommon, Vulkan drivers and fonts for the languages you use. For a terminal-only installation omit nightly and `--with-view`.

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

Keep a secure backup of the three sets of app signing files in `.cache/`. Losing them can prevent in-place updates. Never upload them.

For a system package on Arch Linux x86_64, run `./scripts/package-linux.sh --arch --with-view`, then use `sudo pacman -U` with the newly built `.pkg.tar.zst` in `target/packages/`. When running from the build tree, [start Gateway](gateway.md) in the foreground.

## Install release archives

Choose the ARM64 Android archive and a Linux x86_64 package from the same release. Pick the `desktop.tar.gz` variant or the Arch package for a graphical desktop. Follow the release's `INSTALL.en.md` to check signatures, checksums and filenames. Extract archives into clean directories. Put the Linux package's `usr/bin` on `PATH`.

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
```

## Continue

Run `phone-mcp-ctl --help` in the repository root or the extracted Android directory. Once it lists the available commands, choose [root](root.md) or [Android shell](shell.md). Only one flavor can be installed at a time.
