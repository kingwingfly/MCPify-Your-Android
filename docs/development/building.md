# 构建与打包

[Linux 工具和 Android 组件](../guide/zh/build.md)共用用户指南中的构建步骤。[Termux 静态工具](../guide/zh/termux.md)由 Linux 交叉编译。所有命令从仓库根目录运行。

## 工程边界

稳定工作区包含 core、daemon、proxy 和 ctl。独立的 GPUI 工程使用 nightly，修改共享依赖时检查两份锁文件。APK 在临时容器中编译，宿主机无需 Android SDK、NDK、Gradle 或 JDK。

## Linux 打包

已配对的电脑只需安装桌面工具。Gateway 的日常运行无需 Python。安装包包含 `phone-mcp-proxy`、`phone-mcp-ctl`、配置示例和 systemd 用户服务。需要管理面板和投屏时给打包命令加 `--with-view`。已有用户升级后重启用户服务和 MCP 客户端即可。

**Arch Linux x86_64** 下运行 `./scripts/package-linux.sh --arch`。按脚本最后打印的 `sudo pacman -U` 命令安装。构建不会安装或启动服务。

**其他使用 systemd 的 Linux 发行版** 可运行 `./scripts/package-linux.sh`，在 `target/packages` 得到本机架构的压缩包。检查包内的 `usr/` 目录后按发行版习惯安装到 `/usr`。依赖由系统提供，使用 USB 时需要 ADB。

安装后执行 CLI 示例时，去掉程序名前的 `./target/release/`。已有手机签发的身份凭据和用户绑定可直接沿用。按[配置客户端](../guide/zh/clients.md)导出新的客户端命令。

## 其他平台

- macOS 构建入口为 `./scripts/build-mac.sh` 和 `./scripts/build-view.sh`。平台限制和完整测试命令见 [AGENTS.md](../../AGENTS.md)。

## 发布前

先做[本地回归](testing.md)，再按[发布流程](releasing.md)核验正式签名与归档。文档站独立部署，见[维护指南](website.md)。
