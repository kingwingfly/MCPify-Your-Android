# MCPify-Your-Phone

让 MCP 客户端在 Android 的独立副屏上使用应用。比如，你可以让 Agent 打开计算器，在电脑上看到它按了哪些键，也可以从手机的气泡接手。你在主屏打开同一个应用时，Agent 会停下来。

一台手机可以接入多个用户和设备。手机主人授予或撤销访问权限，每个配对身份只能访问自己的副屏。使用同一身份的客户端共用这些副屏。**副屏隔离只管显示和操作，应用登录的账号、文件和数据仍然共用。** 请只授权你信任的用户。

当前版本为开发版 `0.1.0`。root 版在 ARM64 Android 17 真机和 Linux GNOME Wayland 上验证过。非 root 版在 Android 16 模拟器上跑通了 Shizuku 启动、采集通知和副屏气泡，尚待在无 root 的 ARM64 真机上完整验证。

[首次安装](#首次安装) · [非 root 安装](#非-root-安装) · [模拟器测试](#模拟器测试) · [Linux 安装包](#linux-安装包) · [连接客户端](#连接客户端) · [常驻 Gateway](#常驻-gateway) · [管理面板](#gpui-管理面板) · [操作副屏](#通过-mcp-操作副屏) · [查看投屏](#查看投屏) · [更新已有设备](#更新已有设备) · [开发与测试](AGENTS.md) · [已验证内容和待办](HANDOFF.md)

## 手机上装了什么

| 图标 | 系统设置里的名称 | 类型和包名 | 用途 |
| :---: | --- | --- | --- |
| <img src="artwork/manager.svg" width="42" alt=""> | 棱镜管理 · Prism Manager | 管理界面 `io.local.phonebridge` | 查看状态，批准请求、管理配对身份，管理全部副屏、锁屏策略、采集规则和收件箱 |
| <img src="artwork/capture.svg" width="42" alt=""> | 棱镜采集 · Prism Capture | 无桌面图标的系统适配器 `io.local.phonecapture` | 接收 Android 通知和系统文本分享，交给守护进程 |
| <img src="artwork/display.svg" width="42" alt=""> | 棱镜副屏 · Prism Display | 无桌面图标的副屏宿主 `io.local.vdhost` | 显示气泡和画中画，把人的触摸传给副屏 |

真正处理请求的是手机上的 Rust 守护进程 `phone-mcpd`。它管理证书、副屏归属、操作授权、通知过滤和加密存储。Manager 的收件箱展示其中的记录。停用 Manager 后，已配置的采集和副屏可以继续工作。

电脑上的 `phone-mcp-ctl` 负责部署和配对。`phone-mcp-proxy` 是 Gateway，对 Agent 提供 MCP Server，对手机则是持证的 mTLS 客户端。需要图形界面时，`phone-mcp-view` 提供投屏和 [Linux 管理面板](#gpui-管理面板)。视频和操作都通过加密连接传输。默认用 ADB 转发端口，机主也可以单独开启局域网。

## 首次安装

**已经配对过的手机**可以直接[连接客户端](#连接客户端)。要换版本请看[更新已有设备](#更新已有设备)。下面所有命令都在仓库根目录执行。

两种模式共用第 1 步。手机没有 root 权限时，构建完成后直接跳到[非 root 安装](#非-root-安装)。

### 1. 构建 Linux 工具和手机组件

准备 Rust stable、Zig、C/C++ 编译器、Python 3.11+、ADB、Podman、OpenSSL、`rsvg-convert` 和 ImageMagick。APK 构建在临时容器里运行 JDK 21，首次构建会下载镜像和 D8。

投屏还需要 FFmpeg 开发库、pkg-config、libclang、Wayland/X11、xkbcommon、Vulkan 驱动和可用的中文字体。只编译命令行工具可省略 `--with-view` 和 nightly。

```bash
rustup target add aarch64-unknown-linux-musl
rustup toolchain install nightly
cargo install --locked cargo-zigbuild
./scripts/build-linux.sh --with-view
./scripts/build-android.sh
python3 phone-vd-host/build.py
python3 phone-bridge/build.py
python3 scripts/check-apks.py
```

Gateway、MCP 客户端和投屏窗口都用普通账号运行。通过 SSH 使用时无需启动图形桌面。Gateway 不弹出审批窗口。MCP 客户端保留自己的工具确认设置，手机按配对身份的权限决定能做什么。

### 2. 在新手机上启动服务

连接一台已授权 ADB 的手机，确认手机主人允许该电脑使用 `su`。此流程使用 Magisk、KernelSU 或 APatch 的 `service.d` 启动脚本。

```bash
adb devices
./target/release/phone-mcp-ctl deploy --mode root --no-restart
./target/release/phone-mcp-ctl agent init
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
./target/release/phone-mcp-ctl status --mode root
```

`agent init` 只用于空的手机证书目录。手机本地生成签发私钥和服务端私钥。桌面以后只持有自己的客户端私钥和公开证书。服务默认监听手机的 `127.0.0.1:8765`。

### 3. 按需开启功能

- **只用电脑投屏**时，无需授予任何应用通知读取权限。
- **手机授权提醒**由 Prism Manager 发送。普通会话和部分聊天操作可以直接在通知上批准或拒绝。即使关闭通知，也可以在「远程访问 → 配对身份 → 待审批」处理请求，点旁边的「历史」查看审批结果。
- **手机气泡**需要为 Prism Display 允许发送通知和显示气泡，再在「远程访问 → 副屏」打开「显示副屏气泡」。
- **锁屏时继续使用副屏**需要在「远程访问 → 副屏」打开「允许锁屏后台副屏」。重启守护进程后默认关闭。敏感窗口仍会暂停视频和输入。
- **采集通知**时，只给 Prism Capture 开启通知使用权，并将它的电池策略设为无限制。Manager 的环境检查读取 Capture 自己上报的状态。分享文本也由 Capture 接收。

### 4. 在 Manager 里管理手机

总览显示今日捕获的通知条数、在线身份数和活跃副屏数。「今日捕获」按手机本地日期统计仍保留的通知，不计随手记和分享。点数字即可进入对应页面。快捷控制的开关亮起表示功能开启。关闭远程控制会结束所有运行中的副屏。非 root 版从「远程访问」直接进入副屏管理。

在「收件箱」和「远程访问」里，左右滑动可切换页签，各页会保留自己的滚动位置。在最左页再右滑就能打开侧边栏。如果屏幕上全是会话，可以从顶部页签或列表两侧起滑来切换页面。

刚打开 Manager 时，总览会先显示连接或检查进度，收到结果后再显示通过项和需要处理的问题。如果暂时取不到状态，点检查栏可以重试。检查完成后，点这一栏可查看「设置 → 诊断 → 环境检查」。通知权限、电池策略和副屏气泡的系统入口在「设置 → 系统权限」。

想让 Manager 随手机昼夜切换，请在「设置 → 外观与语言 → 主题」选择「跟随系统」。部分手机会自动把浅色应用变暗，单看画面颜色很难判断当前选项。

总览里的天空跟随手机本地时间，四季按北半球月份变化，无需定位或联网。轻点插画右侧可以换个故事。系统开启减少动画后，场景仍会随昼夜变化，故事可以手动切换。

在「收件箱 → 消息」里可以按联系人或群组、发送人、关键词和本地收录日期筛选。点开会话后先显示最近的消息，再自动补齐历史。从会话条目中间右滑可置顶或取消置顶，左滑可删除。确认删除会清除该会话在本机保存的全部记录，包括筛选条件隐藏的消息。原聊天应用里的消息不受影响。

收件箱的未读徽标表示你在 Manager 里还没看过的消息。打开会话后，停留在屏幕上的消息会标为已读，后台加载的历史保持原状。点会话右上角可整段标为已读或未读。要一次处理旧记录，点「收件箱 → ⋮ → 全部标为已读」并确认。它不会删除消息、改变原聊天应用的未读数或推进订阅绑定的处理进度。

「收件箱 → 捕获规则」管理通知的收录范围、化名和处理方式。点右上角「＋」添加规则，可直接选 QQ、微信，或选「自定义」输入其他应用的包名。也可以从「＋」或导航栏底部写随手记。

「收件箱 → ⋮ → 存储与保留」显示数据库及其辅助文件的占用。默认保留 7 天、最多 50,000 条。修改后确认会立即清理超出范围的记录。收件箱只保存 Capture 收到且符合规则的内容。应用没发出通知、只发摘要或隐藏了正文时，无法从通知还原完整聊天。

## Linux 安装包

已配对的电脑只需安装桌面工具。Gateway 的日常运行无需 Python。安装包包含 `phone-mcp-proxy`、`phone-mcp-ctl`、配置示例和 systemd 用户服务。需要管理面板和投屏时给打包命令加 `--with-view`。已有用户升级后重启用户服务和 MCP 客户端即可。

**Arch Linux x86_64** 下运行 `./scripts/package-linux.sh --arch`。按脚本最后打印的 `sudo pacman -U` 命令安装。构建不会安装或启动服务。

**其他使用 systemd 的 Linux 发行版** 可运行 `./scripts/package-linux.sh`，在 `target/packages` 得到本机架构的压缩包。检查包内的 `usr/` 目录后按发行版习惯安装到 `/usr`。依赖由系统提供，使用 USB 时需要 ADB。

安装后执行下文命令时，去掉程序名前的 `./target/release/`。已有手机签发的身份凭据和用户绑定可直接沿用。曾用 Python 共享的用户可停止旧进程，保留 `agents/` 目录，按[常驻 Gateway](#常驻-gateway)导出新的客户端命令。

## 连接客户端

选择符合你使用方式的一种。给每台设备的每个用户取不同的名字，例如 `workstation-a`。首次登记后保留原配置，重连无需重复签发。

### 只要 MCP

同一 Linux 账号可直接运行下列命令作为 stdio 服务。先用后文任一方式登记 `workstation-a`。只读服务把 `act` 换成 `readonly`。使用已连通的隧道或扫码取得的局域网地址时，去掉 `--auto-adb-forward`。

```bash
./target/release/phone-mcp-proxy stdio --endpoint act --preview silent --auto-adb-forward \
  --config "$HOME/.config/phone-mcp/agents/workstation-a/proxy.toml"
```

接多台手机、跨 Linux 账号共享，或者想在登录后自动运行，请使用下面的常驻 Gateway。

### 常驻 Gateway

在持有配对凭据的 Linux 账号下启动一个 `phone-mcp-proxy`。Gateway 根据本机账号的 UID 允许客户端接入指定路由，再用这条路由的凭据连接手机。一个客户端可以同时连接多台手机。某台离线时，其他路由仍能使用。使用 USB 连接可保持手机局域网监听关闭。

**手机把权限授给配对身份。** 例如，Codex 和 agy 都可以通过电脑上的 `desk` 路由使用手机登记的 `workstation-a`。手机能识别这份配对，无法凭它区分正在使用的客户端。

| 在哪里设置 | 控制什么 |
| --- | --- |
| 电脑的路由 | 哪个 Linux 账号可以通过 Gateway 使用这份配对，以及提供哪些 MCP 端点 |
| 手机的配对身份 | 只读和操作两张证书共用的副屏范围、应用限制、可读会话和进度确认权限 |
| 手机上的临时批准 | 只在发起请求的连接和会话中有效。投屏控制单独批准 |
| 订阅绑定 | 这份身份对一组会话的处理进度。共用绑定就共用进度，使用不同绑定就能分开记 |

**只想把日报和提醒分开**，可给同一身份建两个绑定。**要隔离权限或单独撤销**，请分别配对并配置独立路由。若客户端互不信任，还需用不同的本机账号运行它们。

使用桌面版时，可在[管理面板](#gpui-管理面板)完成配对、路由配置和导出。以下为命令行步骤。

1. 为各路由分别完成一次[手机登记](#用-adb-登记配对身份)。保留每个身份的 `proxy.toml` 和 `pki` 目录。跨账号共享使用手机签发的独立身份凭据。
2. 在桌面账号下创建 `~/.config/phone-mcp/gateway.toml`，权限设为 `600`。安装包提供 `/usr/share/doc/phone-mcp-gateway/gateway.example.toml`。下面两条示例可以单独使用。把名称、路径和 UID 换成实际值。运行 `id -u CLIENT_USER` 可查指定用户的 UID。

```toml
[[route]]
name = "desk"
profile = "agents/workstation-a/proxy.toml"
client_uid = 1001
access = "act"
transport = "adb"

[[route]]
name = "tablet"
profile = "agents/office-tablet/proxy.toml"
transport = "direct"
```

路径相对于这份配置。省略 `client_uid` 时只接受桌面账号。省略 `access` 只提供只读端点，`act` 同时提供只读和操作端点。例中的平板只允许桌面账号读取。**同一 UID 的进程都能接入该 UID 获准使用的路由。** 要隔离互不信任的客户端，需使用不同系统账号和独立手机授权。

- `adb` 使用登记时选定的设备，每条路由单独分配本机端口。若登记文件没有设备信息且 ADB 有多个目标，在对应段落添加 `serial = "设备序列号"`。只在本机保存。
- `direct` 使用凭据中已有的隧道地址或手机私有 IPv4 地址。局域网直连需要机主先在 Manager 开启监听。Gateway 不会替你开通。
- 两种路由都可以配置[备用地址或局域网发现](#免-adb-的局域网直连)，沿用原配对。两项默认都关闭。

3. 在桌面账号下检查配置，导出指定用户的 MCP 启动命令。这两步不连接手机或修改用户绑定。最后一条用于前台运行，选择[登录自启动](#登录自启动)时跳过它。

```bash
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --check
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --print-for 1001
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml
```

4. 按[客户端配置](#客户端配置)合并第二条命令的输出。客户端只运行同一个程序的 `connect` 命令，使用标准输入输出，不需要 ADB、私钥或读取桌面账号的配置。程序路径须对客户端可执行。首次启动服务会把每个配置目录绑定到指定 UID。改给其他用户使用时请单独登记。

默认无窗口。可在[管理面板](#gpui-管理面板)按路由开启自动投屏，或在相应的 `[[route]]` 下设置 `auto_preview = true`。命令行 `--headless` 和 `--preview` 分别强制全部路由关闭和开启自动投屏，使用这两个参数时面板隐藏开关。关闭投屏不会断开 MCP。操作授权方式由机主在 Manager 里选择。按 Ctrl+C 停止 Gateway 并清理它创建的转发。

已连接的会话会在断线后尝试恢复。**如果操作请求发出后连接中断，请先检查手机上的结果。** Gateway 不会自动重发结果未知的写入。手动更换路由、服务端指纹或证书后重启 Gateway 和对应的 MCP 客户端。

#### 同一台手机优先 USB，无线备用

如果常在插线和无线调试之间切换，可以给单条 ADB 路由开启 USB 优先。只接一台已授权的 USB 手机，用持有配对凭据的桌面账号执行下面的命令。把 `desk` 换成路由名。

```bash
phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --prefer-usb desk &&
  systemctl --user restart phone-mcp-gateway.service
```

看到 `Phone verified` 表示已用原配对的只读证书通过 USB 验证手机，并把 `usb_serial` 保存到该路由。前台运行的 Gateway 只需执行第一条命令，再重新启动进程。客户端配置和手机授权保持不变。

- 新建或重连时优先走 USB。拔线后，若同一台手机的无线连接已在 `adb devices -l` 中显示为 `device`，可通过无线 ADB 接替。无线端口变化也能识别。Gateway 不会开启无线调试或自动配对。只使用 ADB 时，手机 daemon 可一直关闭局域网监听。
- 插回 USB 时，已建立的会话可以继续走无线。下一次建立连接时会重新选路。断线时结果未知的操作不会自动重发。
- 要恢复原来的选择方式，在该路由删除 `usb_serial` 后重启 Gateway。已有的 `serial` 和配对文件会保留。

#### 免 ADB 的局域网直连

手机和电脑在同一可信局域网时，**可以不插线、不开 Android 无线调试，直接使用已经配对的手机**。如果电脑收不到组播，建议手填备用地址。这样重启 Gateway 后也能连接，无需修改防火墙。

1. 在 root 版 Prism Manager 打开 **设置 → 手机服务 → 局域网连接 → 开启**，选择连接电脑的那个网络上的私有 IPv4 地址。手填地址时可以不勾选「允许局域网发现」。
2. 在 Prism Gateway 选中路由，点 **编辑 / Edit**。在 **手机备用地址 / Fallback address** 填手机的内网 IPv4 或电脑 `/etc/hosts` 里的别名。手机显示 `192.168.1.42:8765` 时只填 `192.168.1.42`，端口沿用配对配置。清空这个字段即可移除备用地址。
3. 点 **检查配置 / Review → 保存配置 / Save route → 重启网关 / Restart Gateway → 确认应用 / Apply now**。使用用户服务时也可以在桌面账号下运行 `systemctl --user restart phone-mcp-gateway.service`。Agent 的 MCP 配置不用改。

**使用本机别名**时，假设电脑的 `/etc/hosts` 里有一行 `192.168.1.42 my-phone`，备用地址只需填 `my-phone`。Gateway 每次需要这个备用地址时都会重读该文件，不查询 DNS。别名须指向当前子网上唯一的私有 IPv4。修改映射后无需重启 Gateway，已有连接也会保留到断开。

如果直接编辑桌面账号的 `gateway.toml`，在对应的 `[[route]]` 里加入 `lan_fallback = "my-phone"` 或 `lan_fallback = "192.168.1.42"`，保存并重启 Gateway。导出的 MCP 配置不含手机地址或别名。

| 想怎样连接 | 路由设置 |
| --- | --- |
| 插线优先，拔线走局域网 | 保留 `transport = "adb"` 和 USB 配置。配置了 USB 优先时，依次尝试 USB、已授权的无线 ADB、局域网。只想用 USB 和局域网时，保持无线调试关闭 |
| 日常完全不用 ADB | 选 `transport = "direct"`。面板会移除该路由的 `serial` 和 `usb_serial`，手改时也要删除这两项。先试原配对配置中的 `target_addr`，再试局域网备用地址或发现 |
| 手机 IP 经常变化 | 在手机开启监听时勾选「允许局域网发现」，在 Gateway 的路由编辑页打开「局域网发现 / LAN discovery」或设置 `lan_discovery = true`。可以和手填地址同时使用 |

**如何确认连上了哪台设备？** 在 Manager 的「设置 → 手机服务」查看当前直连的配对身份。「远程访问 → 配对身份」也会给这些身份标上「局域网」。同一配对下的多个客户端共用一个名字。通过有线或无线 ADB 转发的连接都显示「已连接」。没有活动连接时显示「空闲」。

Gateway 只在新建连接或断线重连时选路。主连接不可用时，会尝试备用地址和已启用的发现途径。每次都会用原配对证书核对手机。切换连接后需要重新批准临时操作权限。结果未知的操作不会自动重发。

**开启发现后**，手机每两秒向 `239.255.84.77:38765` 发送一次本地 UDP 组播。报文不含设备名、证书或配对信息。同网设备能看到服务类型、来源地址和端口。Gateway 还可以在已认证的 ADB 连接上查询手机当前允许发现的地址。自动获取的地址只留在内存中，Gateway 重启后会忘记。两端关闭发现后，手填地址仍可使用。

**要停止直连**，在 Manager 的「手机服务」点「关闭」。所选地址或网络接口失效、daemon 重启也都会关闭监听并断开直连。恢复时需要在手机上重新选择地址并开启监听。若地址变了，请更新 `/etc/hosts` 映射或手填的 IP，也可以使用发现。开启了客户端隔离的 Wi-Fi 也可能阻止直连。

### 客户端配置

在 Prism Gateway 选中路由，点 **MCP 配置**，选择客户端后复制。面板一次导出一条路由。需要该用户的全部路由时，在 Gateway 所在账号运行下面的命令，将 `1001` 换成 Agent 进程的 UID，`agy` 换成表中的选项。

```bash
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml \
  --print-for 1001 --client agy
```

要让客户端记住[默认绑定](#让不同任务分别记住进度)，点「默认绑定」旁的下拉按钮，从手机为此配对身份创建的绑定中选择。命令行导出时同时指定路由和绑定名，例如下面的 Codex 配置。

```bash
phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml \
  --print-for 1001 --route desk --client codex --default-subscription daily
```

按名称导出时，Gateway 需要正在运行并且能连接手机。它把名字换成固定的绑定 ID，保存在项目配置里。之后在手机把 `daily` 改成「项目日报」，原来的配置仍然有效。删除后再建同名绑定会得到新的 ID，需要重新选择并导出。

如果旧配置里的 `--default-subscription` 后面还是名字，请在升级后重新导出一次。新版使用 `b:` 开头的 ID。旧配置仍能连接，按名字设置的默认绑定和自动确认偏好会停用。没有设置默认绑定的项目无需改动。

默认只读新增消息。在手机授予「确认订阅进度」后，可为有操作端点的路由加上 `--ack-after-summary`。复制配置后替换项目里这条路由原有的 MCP 条目，再重新连接客户端。修改此偏好无需重启 Gateway。

| 客户端 | `--client` | 项目内的文件 |
| --- | --- | --- |
| [Codex](https://developers.openai.com/codex/mcp/) | `codex` | `.codex/config.toml` |
| [Antigravity CLI](https://antigravity.google/docs/mcp/) | `agy` | `.agents/mcp_config.json` |
| [Claude Code](https://code.claude.com/docs/en/mcp) | `claude` | `.mcp.json` |
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness/blob/master/docs/user/guide/mcp-memory.md) | `dsh` | `phone.cordis.yml`，用 `dsh web --patch ./phone.cordis.yml` 加载 |
| [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/) | `gemini` | `.gemini/settings.json` |
| [Cursor](https://cursor.com/docs/context/mcp) | `cursor` | `.cursor/mcp.json` |
| [VS Code](https://code.visualstudio.com/docs/agents/reference/mcp-configuration) | `vscode` | `.vscode/mcp.json` |
| [OpenCode 2](https://opencode.ai/docs/mcp-servers/) | `opencode` | `opencode.jsonc` 的 `mcp.servers` |
| 通用 JSON | `json`（默认） | 合并到客户端的 `mcpServers` |

导出只打印配置。请保留文件里原有的设置，合并新条目后从项目目录启动客户端，按提示核对项目和启动命令。只读路由只有 `-readonly`，允许操作的路由另有 `-act`。同一路由的多个客户端共用一个手机身份和副屏范围，需彼此隔离时请分别登记。

同账号直接连接手机时，`phone-mcp-ctl print-mcp-config` 也支持表中的 `--client` 选项。该命令生成的启动参数引用本地 `proxy.toml`，只适合持有对应凭据的账号。

### 从 SSH 使用 Agent

在上面的例子中，Agent 进程的实际 UID 必须是 1001 才能接入 `desk`。可在启动 Agent 的环境里用 `id -u` 核对。SSH 登录名、项目目录和 MCP 客户端名称都不参与认证。

```text
Agent 进程 ──标准输入输出── phone-mcp-proxy connect
                                   │ 本机 Unix socket
                            桌面账号的 Gateway
                                   │ 双向认证 TLS，经 USB 转发或直连
                            手机上的 phone-mcpd
```

Gateway 创建监听 socket，连接双方都核对内核提供的 UID。手机按该路由的证书检查应用权限和副屏归属。只需由 Gateway 持有路由凭据和 USB 调试权限。若客户端账号也能直接使用已授权的 ADB，它还拥有一条独立的调试通道。需要账号隔离时，请同时隔离 ADB 服务和设备权限。

### 给配对身份分配权限

在 root 版 Prism Manager 打开 **远程访问 → 配对身份**（Remote → Identities），点选要管理的身份。Manager 新配对默认选「仅配对」，消息、进度、副屏和投屏都关闭。用同一身份接入的 Codex 和 agy 共用这些设置。要让两个客户端有不同的权限，分别配对。

**只给 QQ 开点按和滑动**可以这样做。

1. 在「应用与副屏」选择「可操作」，关闭「其他应用」。点「添加应用」选 QQ，已有 QQ 时直接点这一行。
2. 先点「仅观看」清空操作权限。把「点按」和「滑动与拖动」设为「会话确认」或「自动允许」。如果需要自己建副屏，再开放「启动与重开」。要允许任务结束后清理副屏，还需单独选择「销毁副屏」。
3. 点「完成 → 保存更改」，核对权限后确认。重新连接客户端的 `-act` 端点。启用后可以使用 `tap` 和 `swipe`。打开「其他应用」会让未列出的应用也可用，在可操作模式下需手机会话确认。

| 使用场景 | 在手机上怎么选 |
| --- | --- |
| 总结工作群的通知 | 关闭副屏，在「捕获的消息」只勾选工作群。历史查询不改手机未读数 |
| 日报自动推进，告警只读 | 「确认进度」保留「禁止」，在「按绑定设置」里单独给日报授权。绑定改名保留例外，删除再建按默认值执行 |
| 只想在电脑看操作过程 | 允许对应应用，在「桌面投屏」选「仅观看」。电脑需要有操作端点的路由和图形桌面 |
| 允许从电脑手动控制 | 「桌面投屏」选「可操作」，在投屏窗口切换控制。首次输入需在手机单独批准。销毁还要打开「允许请求销毁副屏」，每次在手机确认 |

**禁止**会拒绝对应操作。**每次确认**只允许当前请求。**会话确认**只在同一连接、同一 MCP 会话和同一应用内复用，确认进度按绑定分别计时。**自动允许**可跳过普通请求的审批。副屏操作、投屏控制与确认进度分别授权，Gateway 不弹审批框。

**点按也可能发出消息。** 禁止「发送与提交」会拦截可识别的发送按钮、明确提交文字和回车。应用仍可能把表情、图片或其他点击直接当作发送。只想读消息时，关闭副屏并只共享所需会话。敏感操作仍需逐次批准。

普通授权到期后，下一次操作会产生新请求。Prism Manager 按系统的锁屏通知设置显示提醒。隐藏详情时，锁屏只提示有请求待处理。允许显示详情时，展开通知可见操作摘要、配对身份名称和指纹前缀。在锁屏上点「允许」或「拒绝」后，请按系统提示解锁。Manager 会等待解锁完成，核对原请求，交给手机服务确认。如果按钮恢复且请求仍在，可以重新选择。

- **允许 10 分钟**是每条普通操作请求的默认选项。需要更长时间时，点通知上的「选时长」直接打开这条请求。滑条有 10 分钟、30 分钟、1 小时、2 小时、4 小时、8 小时和不限时七档。选好后点「允许」，打开滑条不会延长审批倒计时。
- **在 Manager 选时长**时，打开「远程访问 → 配对身份 → 待审批」，拖动滑条后点「允许」。最右端的「不限时」只对当前连接和 MCP 会话有效。授权从批准时开始计时，操作不会续时。电脑手动控制投屏要在 Manager 单独选时长并批准。
- **提前结束**时，在「远程访问 → 配对身份」点选对应身份，查看临时授权和剩余时间。点「结束授权」并确认，会断开该身份当前获得临时授权的操作和投屏控制连接。配对、应用策略和消息共享保持不变。
- **允许一次**只批准本次请求。副屏上的微信、QQ、钉钉、飞书、Telegram、系统短信和 Google 信息支持此操作。通知会标明应用以及识别出的发送、回复或输入并提交动作，隐藏正文和收件人。要核对实际聊天对象或消息内容，请先看副屏。
- **查看**会打开 Manager 待办。需要审批的双击、长按、坐标点击、发布、评论、删除、支付和授权都要进去核对。任何请求都可以直接拒绝。

点通知正文也能打开待办。55 秒内未确认、暂停、撤销或断开连接都会中止请求。通知能否在屏幕顶部弹出取决于 Android 的通知渠道与勿扰设置。请仅向可信应用开放通知读取权限，通知监听服务可能访问通知动作。

**查看授权历史**时，请解锁手机，打开「远程访问 → 配对身份 → 历史」。这里保留最近 100 次手机审批，显示 配对身份名称、证书指纹前缀、请求类型、时间和结果。记录在手机上加密保存，只有 root 版 Manager 可以读取或清空。清空不会撤销已有授权。历史只记录触发审批的请求，已放行会话里的后续操作和自动执行的操作不会逐条出现。输入内容、点按位置和屏幕内容均不写入历史。

**SSH 断开后继续运行**需要 Gateway 和任务进程都留在后台。先按[登录自启动](#登录自启动)启用服务。如需在最后一次注销后仍运行，管理员可以执行 `sudo loginctl enable-linger GATEWAY_USER`。这会让该账号的 systemd 用户管理器随系统启动，并在注销后继续运行，影响它管理的全部用户服务。用 `loginctl show-user GATEWAY_USER -p Linger` 检查，用 `sudo loginctl disable-linger GATEWAY_USER` 撤销。

在持有 Zellij 会话的账号下新建会话，可使用 `systemd-run --user --scope zellij attach -c phone-work`。在会话里按原来的方式启动 Agent，提交任务后 detach。再次登录时用 `zellij attach phone-work` 返回。`--user` 选择当前用户的服务管理器，切换账号需另行处理。若 Zellij 或 Agent 由另一个账号的用户管理器托管，需另行检查那个账号的生命周期。机器重启不会恢复原进程，手机、USB 转发或隧道也必须保持可用。

### GPUI 管理面板

在运行 Gateway 的桌面账号下打开应用菜单中的 <img src="packaging/linux/io.local.phonemcp.Gateway.svg" width="24" align="center" alt=""> **Prism Gateway**，或运行 `phone-mcp-view --panel`。自定义配置时加上与服务相同的 `--config /path/to/gateway.toml`。面板按需打开，关闭它不影响服务或已连接的客户端。只需要 MCP 时可一直使用无窗口版。

**第一次接入**可以先开面板，无需事先创建配置或启动 Gateway。点「添加设备」，选择一种接入方式。

| 接入方式 | 步骤 |
| --- | --- |
| USB 配对 | 连接一台已授权 ADB 的手机，填写新 配对身份名称并提交。核对电脑和 root Manager 中的请求摘要，在手机批准后回面板取回授权。手机无需开启局域网监听 |
| 二维码 | 输入电脑的局域网 IPv4 地址，使用 root Manager 扫码，核对地址、名称和摘要后批准。在电脑输入手机显示的服务端指纹前 16 位。二维码有效期 3 分钟，请勿转发 |
| 已有配置 | 填写已有身份的 `proxy.toml` 路径，适用于已经配对的设备或经 CLI 登记的非 root 设备 |

填写路由名和运行 Agent 的 Linux 账号 UID，按需开启「只读和操作」或自动续期。默认只读。保存后可确认重启默认的 systemd 用户服务，自定义配置或前台服务请手动重启。重启会断开现有会话。第一次安装还需按[登录自启动](#登录自启动)启用服务。

选中路由，点 **MCP 配置**，按[客户端配置](#客户端配置)复制到对应项目。导出内容包含连接命令、路由和选定的偏好，凭据留在桌面账号。**编辑**可更名、切换传输方式和移除路由。移除路由不会撤销手机上的身份，原有的 UID 绑定也会保留。如需让该身份失效，请在手机撤销相应的配对身份。

**运行中**可以随时打开面板查看或管理连接。

- 左侧列出本机路由，顶部显示持有凭据的网关账号。选中路由可查看手机型号、手机签发的配对身份、获准接入的客户端账号，以及该路由的 MCP 连接数。缺少型号或身份信息时显示「—」。面板通过独立只读会话获取状态，点「刷新」可立即检查连接。
- 面板汇总共享会话数、确认进度权限、应用范围和副屏权限。「按应用可用」列出至少在一个应用中开放的动作。单个应用的具体规则请在 Manager 核对。面板不列出权限清单里的应用名、会话名或消息。手机未报告的权限显示「未知」。
- **当前操作**显示最近发起且尚未结束的 MCP 调用、耗时和并发数。手机报告有待审批请求时，面板提示「等待手机确认」。状态按路由刷新。同一身份的多个客户端可能同时工作，短暂调用也可能在两次刷新之间完成。
- 展开 **绑定**，即使没有客户端连接，也可以查看当前身份可读的绑定、待处理数、上次确认时间，以及是否暂停或有历史缺口。点「刷新绑定」更新列表。查看列表不会确认进度。
- 展开 **客户端**，每行是一条 MCP 连接。比如 Codex 同时连接只读端和操作端，就会有两行。每行显示默认绑定和当前操作。客户端名称由客户端报告，无法识别时显示「其他客户端」。
- 使用手机确认时，操作端还会显示临时授权剩余时间或「至断开」。同一连接有多份授权时显示最晚到期的一份。其他应用或绑定仍可能要求确认。只有手机确认该连接在等待审批时，才会标出等待。只读端和无法取得时长的连接显示「—」。同一路由上的客户端共用配对身份，各条连接单独审批。
- **断开**只结束当前客户端连接，客户端可重新连接。**暂停接入**同时拒绝后续连接，重启后仍生效。**暂停全部接入**作用于这一个 Gateway 的全部路由。恢复后按需重新连接客户端。其他电脑、手机上已经执行的操作和副屏均不受影响。
- **自动投屏**位于「虚拟副屏」标题旁，默认关闭。打开后，该路由的 Agent 在副屏上启动应用时，桌面会自动打开一个投屏窗口。面板把选择保存到 `gateway.toml`，当前连接立即生效。关闭开关只影响之后的自动弹窗。手动关掉窗口后，同一批副屏不会反复弹出。
- 操作路由有副屏时点「打开投屏」可查看和手动操作。需要独占本机控制时先暂停该路由。即使服务以 `--headless` 启动，桌面用户也可以手动打开投屏。
- 点投屏窗口最右侧的 **×** 或面板的 **关闭投屏（Close viewer）**，只会关掉本机投屏窗口，无需手机审批。手机副屏、气泡和 Agent 任务继续运行。想再看时点「打开投屏」。
- 在 GNOME 上，点投屏窗口右上角的图钉，再选系统菜单里的 **置顶（Always on Top）**。菜单里的勾表示已置顶，再选一次即可取消。窗口最大化时先还原。置顶只影响当前电脑窗口，手机接手期间也能用。
- 面板只接受运行 Gateway 的账号管理。最近活动只在内存中保留时间和事件类型，不保存输入文字、画面或 MCP 参数。手机上的全局管理、授权和撤销仍在 Prism Manager。

### 登录自启动

在已安装 Gateway 并配置好路由的 Linux 账号下运行。用户服务默认读取 `XDG_CONFIG_HOME` 下的 `phone-mcp/gateway.toml`，通常是 `~/.config/phone-mcp/gateway.toml`。若手动启动过同一路由，请先用 Ctrl+C 停止。以下命令不加 `sudo`。

```bash
phone-mcp-proxy gateway --config "${XDG_CONFIG_HOME:-$HOME/.config}/phone-mcp/gateway.toml" --check
systemctl --user daemon-reload
systemctl --user enable --now phone-mcp-gateway.service
systemctl --user status phone-mcp-gateway.service
```

服务随 systemd 用户管理器启动，默认无窗口。仅登录 SSH 即可使用。旧版从图形会话自启动，升级后执行一次以下命令迁移启动目标。

```bash
systemctl --user daemon-reload
systemctl --user reenable phone-mcp-gateway.service
systemctl --user restart phone-mcp-gateway.service
```

手动编辑配置文件后执行 `systemctl --user restart phone-mcp-gateway.service`。要停用并取消自启动，执行 `systemctl --user disable --now phone-mcp-gateway.service`。若从源码构建版迁移，记得用安装后的 `phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --print-for 1001` 重新生成客户端配置，替换示例 UID。

### 用 ADB 登记配对身份

在有管理权限的可信电脑上，由桌面账号登记一次。使用常驻 Gateway 时，登记后回到路由配置，跳过最后一条命令。同账号直接连接单台手机时，才把最后一条命令输出的 `mcpServers` 合并到客户端。

```bash
profile="$HOME/.config/phone-mcp/agents/workstation-a"
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent enroll --name workstation-a
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config
```

已登记的账号直接复用 `$profile/proxy.toml`。如果连接了多台手机，登记时用 `--serial` 选择目标。

### 新电脑扫码接入

适用于已初始化手机 CA 的 root 版和可信局域网。**确认扫码授权会打开手机的局域网监听。** 想保持关闭时，请用下一节的文件配对。

在新电脑上将 `192.168.1.23` 换成本机局域网 IPv4 地址。电脑会生成两把客户端私钥，并在临时端口等待手机连接。

```bash
profile="$HOME/.config/phone-mcp/agents/office"
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent pair --name office --listen 192.168.1.23:0
```

1. 3 分钟内用可信的本地扫码工具读取终端中的二维码，在手机上选择 Prism Manager。若扫码工具只返回文本，点「远程访问 → 配对身份」右上角的「＋」新建配对，粘贴配对链接。已配对电脑日常连接无需再添加。请勿转发链接或上传截图。终端放不下时可加 `--svg "$profile/invite.svg"`，扫码后删除文件。
2. 在解锁的手机上核对电脑地址、配对身份名称和完整申请指纹，再点批准。手机会向这台电脑送回签发的证书。
3. 在 Manager 的「设置 → 手机服务 → 手机服务证书」下找到指纹，将前 16 个十六进制字符连续输入电脑终端。成功后可运行 `./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config`。此配置直连手机，无需管理 ADB。

扫码批准后只开启选定地址的监听，局域网发现保持关闭。在「设置 → 手机服务」可随时关闭监听。地址变化后可在这里选择新地址，在电脑上[填写备用地址或启用局域网发现](#免-adb-的局域网直连)。无需重新扫码。

### 另一台电脑通过隧道接入

把管理用的 root ADB 权限留给手机主人。远端电脑需要一条由主人提供的专用隧道，把本机回环端口转发到手机的 `127.0.0.1:8765`。以下步骤只交换申请和批准文件，双方通过另一条可信渠道核对命令输出的 SHA-384 摘要。

1. 新电脑生成本地密钥，将 `$profile/pki/request.json` 交给主人。

```bash
profile="$HOME/.config/phone-mcp/agents/workstation-b"
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent request --name workstation-b
```

2. 主人在管理电脑核对申请人、名字和摘要，用实际摘要替换 `REQUEST_DIGEST`，把申请交给手机。

```bash
./target/release/phone-mcp-ctl agent submit --name workstation-b --request request.json --sha384 REQUEST_DIGEST
```

在解锁的手机上打开 **Prism Manager → 远程访问 → 配对身份 → 待审批**，核对名称和完整指纹，选择批准或拒绝。批准后在管理电脑取回 `grant.json`，交给申请人。

```bash
./target/release/phone-mcp-ctl agent collect --name workstation-b --sha384 REQUEST_DIGEST --output grant.json
```

已有管理权限的主人也可直接用 `agent approve` 代替上述提交、手机确认和取回步骤。请始终把有 root 权限的 ADB 电脑视为管理员。

3. 新电脑核对批准文件摘要，替换 `GRANT_DIGEST`，安装证书并导出使用现有隧道的配置。

```bash
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent install --grant grant.json --sha384 GRANT_DIGEST
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config --auto-adb-forward=false
```

### 管理配对身份

打开 **远程访问 → 配对身份**（Remote → Identities）。列表里每行是一份配对，显示它的连接数和绑定数。点开后能分别看到只读连接、操作连接和订阅绑定。点「订阅绑定」可查看或修改进度。展开「配对证书」可核对操作证书的指纹、到期时间及续期设置。

**为什么没开客户端也有连接？** 手机统计的是通过认证的连接。投屏和 Gateway 的状态查询也会建立连接，同一个客户端还能同时连接只读和操作端点。顶部「已连接」表示 Manager 连上了手机服务。最近活动只保留到本次服务结束。

在「应用与副屏」[按应用分配权限](#给配对身份分配权限)。关闭「其他应用」且列表为空时，所有应用都被禁止。受保护的应用和安全窗口仍受全局限制。已有配对首次编辑时会保留原有消息来源限制。解除这项限制可能使之前被挡住的已共享会话恢复可读。

主人可以在这里撤销登记。命令行对应 `./target/release/phone-mcp-ctl agent list` 和 `./target/release/phone-mcp-ctl agent revoke --name workstation-b`。撤销会使该身份的两张证书同时失效。

## 证书续期

客户端证书有效期为 30 天。**常驻 Gateway 自动续期需两边都同意**。在手机 Manager 打开对应身份的「配对证书」，启用「证书自动续期」，并在电脑上对应的 `[[route]]` 段加入 `auto_renew = true`，重启 Gateway。两边默认都关闭。

Gateway 启动后和路由空闲时检查有效期，通常每小时一次。到期前 7 天才会通过手机已授权的签名通道申请续期。USB 复用独立转发，配置备用地址或开启发现后也可通过已验证的局域网地址续期。只读客户端仍只有只读权限。续期后新连接自动加载证书。**持续使用的连接和投屏窗口会推迟续期**，请在到期前留出空闲时间。临近到期时可停用客户端、关闭投屏并重启 Gateway。

普通单配置代理直连局域网时在启动阶段检查。手动维护时，选用下列一种方式。

```bash
profile="$HOME/.config/phone-mcp/agents/workstation-a"
# 使用已连通的地址，需手机预授权
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent sync

# 手机主人通过管理 ADB 按需续期
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent renew --if-due
```

- 管理 ADB 可去掉 `--if-due` 提前续期。手动更新后请重启正在使用该配置的客户端和 Gateway。
- 保留原配置目录，包括 `pki/request.json` 和两把客户端私钥。续期后重新连接客户端即可使用原副屏。旧连接会失效，其他 Agent 不受影响。
- 若签名续期请求已发出但结果不明，`pki/renewal.pending` 会阻止自动重发。先在手机核对当前 Act 指纹。若已换证，用原申请摘要执行 `agent collect`，再对原配置运行 `agent install --renewal --grant grant.json --sha384 GRANT_DIGEST`。安装成功会清除标记。只有确认请求已经结束且手机仍使用原证书时，才可手动移除此标记。
- 已过期或已撤销的证书不能通过网络自助续期。重新登记时使用新配置目录，复用名字前先撤销旧登记。

### 更换手机服务端证书

服务端证书有效期为 365 天。机主可在「设置 → 手机服务 → 手机服务证书」核对当前指纹后更换证书，手机 CA 保留。每台电脑都需要通过可信渠道核对 Manager 显示的 **新指纹全文**，再更新各自的配置并重连。把下面的占位符换成不含空格的 96 位十六进制指纹。

```bash
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent trust-server --sha384 NEW_SERVER_SHA384
```

## 查看投屏

**手机有气泡，电脑没有窗口**时，在运行 Gateway 的桌面账号打开 Prism Gateway，选择对应路由，点击「打开投屏」。以后希望自动看到画面，可打开「自动投屏」。没有图形会话时，Gateway 继续处理 MCP 请求。经 SSH 连接的 Agent 不会把窗口转发到 SSH 客户端。

如果窗口显示 **Waiting for virtual display**，试着对已接入的 Agent 说「请在新副屏上打开计算器，算一下 23 × 19」。按所选授权方式批准后，窗口应出现计算器。若使用其他品牌的计算器，请换成手机上实际安装的包名。

**展开气泡或旋转手机**后，手机上的守护进程会让正在运行的副屏适应气泡内框。应用会按新尺寸重新排版，电脑投屏也会跟着变。无需手动指定分辨率或重建副屏。部分应用会自行限制横屏或显示比例。

**Linux 投屏窗口有黑边**时，先还原为浮动窗口。窗口会按照收到的视频比例调整大小，保留完整画面。最大化、全屏或平铺时由桌面决定窗口大小，宽高比不一致时会留边。

**投屏默认只观看。** 点工具栏的「观看」切换控制。鼠标点击和拖动需要同时开放点按与滑动。原始输入只支持会话确认或自动允许的动作，无法使用「每次确认」代替。切换副屏、断线或输入失败会退出控制。点右上角 × 只关闭本地窗口。

**销毁副屏**会同时关闭手机上的气泡。root 模式下，从投屏窗口请求销毁时，即使已经获准控制，也要在 Manager 单独确认这一次。等待期间如果有人操作了副屏，旧的销毁请求会失效。请先核对当前画面，再决定是否重新请求。

重排时，守护进程会等已提交的普通点击或滑动结束，连续手势则会被取消。重排前还在等待批准的操作会失效。Agent 应先观察新画面，再决定下一步。切到画中画（PiP）时只缩放预览。

**在气泡里打字**时，副屏和电脑投屏的分辨率保持不变，画面贴顶。Prism 把键盘挡住的区域告诉当前应用，让它把输入框移到键盘上方。按返回键会先收起键盘。每次重排后，Agent 都需要重新观察界面。部分系统缺少这个窗口接口，有些全屏应用也会忽略底部留白，这时输入框可能仍被遮住。

| 手机上的操作 | 对这块副屏的影响 |
| --- | --- |
| 触摸气泡里的应用或输入文字 | 暂时拒绝 Agent 的新操作。最后一次操作后约 5 秒恢复，收起气泡或切到画中画可提前结束这次等待 |
| 在 Linux 投屏中点按、滚动或输入 | 同样让 Agent 暂停操作这块副屏约 5 秒。收起手机气泡不会提前结束电脑端的等待 |
| 双击展开画面顶部，再点锁 | 持续由你操作，直到手动解锁。锁只限制操作，有读取权限的 Agent 仍可观察 |
| 收起气泡、关闭画中画，或在 Manager 关掉气泡显示 | 保留副屏，Agent 可以继续操作 |
| 把气泡拖到 ×，或在系统气泡菜单中移除它 | 结束相应副屏和任务，电脑停止显示这块屏。其他副屏和 Agent 配对不受影响 |
| 在手机主屏打开同一个应用，Android 将该任务移回主屏 | 保留手机上的任务，结束原副屏。Agent 无法跟到主屏，等你离开该应用后才能显式恢复到新副屏 |

**关闭 Linux 窗口**时，关 Prism Gateway 管理面板不影响投屏或 MCP。只关投屏窗口也会保留副屏和 MCP。停止后台的 `phone-mcp-gateway.service` 会断开它的 MCP 连接并关闭它启动的投屏窗口。手机上的副屏独立运行，默认空闲 10 分钟后回收。

对应的 `phone-act` 工具是 `manage_virtual_display`。创建时可以传入以下参数，后续操作使用返回的 `display_id`。

```json
{"op":"create","name":"demo","package":"com.android.calculator2","width":720,"height":1280,"dpi":300}
```

| 看到的现象 | 如何处理 |
| --- | --- |
| 窗口没有系统标题栏 | 拖动工具栏左侧六个点或空白处。GNOME 下优先使用原生 Wayland，也支持 X11 |
| 电脑显示 **Moved to your phone** | 主屏已接手。先在手机上离开该应用，再点 **Reopen on virtual display** |
| 电脑显示 **Privacy Shield Active** | 检查锁屏策略和当前应用。安全窗口或无法确认窗口状态时，视频会暂停 |
| Codex 显示 `not started`，工具数大于零 | [按需启动](https://github.com/openai/codex/blob/main/codex-rs/features/src/lib.rs)时会先展示缓存的工具，首次调用时才建立连接 |
| Codex 列出端点却显示 0 个工具 | 若启动错误含 `-32020` 和 `MCP-Protocol-Version`，更新客户端配置引用的 `phone-mcp-proxy`，重新加载 MCP 或重启客户端。还需检查桌面上的用户服务、UID、路由暂停状态和手机连接 |
| Codex 提示无法交互审批，手机没有收到请求 | 先检查客户端是否取消了调用。可在交互式会话核对当前画面，再决定是否批准。手机上的授权只处理已到达手机的请求 |
| 多个客户端同时使用时，新连接立刻关闭 | 每条路由最多同时连接 8 个端点。读取和操作各占一个名额。先关闭不再使用的客户端，再重试 |
| 只想关闭电脑画面 | 点投屏窗口最右侧的 **×** 或按 **Alt+F4**。手机副屏、气泡和 MCP 连接保留 |
| 想结束一个副屏 | 选中对应标签，切换到控制模式，点 **⋮ → 销毁副屏（Destroy virtual display）**。在 root 手机上核对并单独批准。这会结束该副屏任务并移除气泡，其他副屏及 MCP 连接保留 |
| 只想试一下投屏 | 在桌面运行 `python3 scripts/test-adb-linux.py --live-preview`。它使用临时服务，不接入正式气泡和锁屏策略 |

## 让 Agent 总结捕获消息

在 root 版 Prism Manager 中打开 **远程访问 → 配对身份**，点选已配对的身份，进入 **共享捕获消息**。勾选要共享的群组或联系人，点「完成选择」返回授权页。此时选择仍是草稿。点「保存更改」并确认才会授权。要接着绑定已有订阅，可直接点顶部的「订阅绑定」，核对并保存后会自动进入。列表只包含已经由 Capture 收录的会话。保留旧的消息来源限制时，来源应用也必须在该范围内。

每个群聊或联系人只需勾选一次。部分通知没有群聊标记。只有应用、会话标识、群名和发送人都能和已确认的群消息对应时，手机才会把它们一并共享。无法确认的消息仍留在手机收件箱里。旧版群聊授权不会自动扩大，需要时可先撤销并保存，再重新选择并保存。

重新连接客户端的只读端点。可以让 Agent「只用捕获消息总结这个群今天的讨论，列出结论和待办，不打开聊天应用」，也可以让它「在接下来的五分钟里等这个群提到开会，有消息就告诉我」。

通知可能有缺漏，也可能只有摘要。即使读完了全部结果，也只能说明读完了当前可见的捕获记录。Agent 应说明查询范围和可能的遗漏。

- **默认关闭。** 授权后，同一配对身份下的所有客户端都能随时读取该会话保留的历史和后续通知，无需逐次批准。读取不会改变未读状态。非 root 版不开放此功能。
- **可见内容。** 发送人和私聊标题使用化名，群名及脱敏后的正文可见。正文可能含有参与者自己写入的姓名等信息。手记、分享内容、捕获规则和其他会话不对 Agent 开放。
- **撤销。** 取消勾选或点「清空选择」，再完成选择并保存。旧连接的读取权限随之失效。
- **已删除的会话。** 删除捕获记录会保留原授权。已不在列表中的会话单独计数，不参与勾选或清空。要一并撤销这些授权，点提示旁的「移除」，再点「完成选择 → 保存更改」并确认。
- **会话识别。** 手机按应用、通知会话标识和群聊或私聊类型区分记录。标题末尾的「（100条以上新消息）」等未读计数会被去掉，归回原会话的消息沿用原会话授权。如果应用只提供标题，同一应用中同类型、同名的会话可能被合并。授权前请在收件箱核对。

### 查看谁能读这个会话

在 root 版 Manager 打开 **收件箱 → 消息**，进入会话后点顶部标题。**读取权限**列出已授权的配对身份及当前可读状态。**消息订阅**列出包含这个会话的订阅，每个绑定旁的数字只统计该会话的待处理消息。「无读取权限」表示绑定暂时无法读取，和「0 条待处理」含义不同。

| 想做什么 | 在会话详情里操作 | 影响范围 |
| --- | --- | --- |
| 停止某个身份读取 | 点身份旁的「撤销」 | 该身份的所有客户端失去相应的会话授权。消息、绑定和进度保留。撤销最后一个会话时，一并关闭该身份的确认进度权限 |
| 让一份订阅停止接收 | 在对应订阅下点「移除来源」 | 清除此来源在该订阅各绑定中的进度。其他来源、历史消息和读取授权保留 |
| 清理手机上的捕获记录 | 点「仅清除历史」 | 清除打开详情或上次刷新时已有的记录，包括被筛选隐藏和待处理的消息。此后到达的消息保留。读取授权与订阅继续生效 |

如果会话是唯一来源，按钮会显示「删除订阅」。确认后，该订阅的全部绑定和进度都会删除。要保留这些绑定，请先在订阅页添加其他来源。

从消息列表左滑点「删除」也能进入这个页面。每项操作都单独确认。遇到授权或订阅已更改的提示，请重新核对当前内容再操作，旧草稿不会覆盖新设置。

### 搜索和等待新消息

先调用 `list_shared_conversations`，用返回的 `conversation_id` 调用 `read_shared_messages`。一次只查一个已授权会话。

- **查历史**时，`query` 在脱敏后的正文中按字面匹配，忽略大小写。可以传入通知时间范围 `since_ms`（含）和 `until_ms`（不含），单位为 Unix 毫秒。默认返回最新 50 条，每页最多 100 条。读取更早的消息时保留首次返回的 `snapshot_ms` 和筛选条件，把 `next_offset` 作为下一页的 `offset`。
- **从现在开始等**时，用会话列表里该会话的 `cursor` 作为起点。下面的调用会等到新捕获的正文中出现「开会」，最多等 20 秒。省略 `query` 可等任意新消息。

```json
{"conversation_id":"…","after_cursor":"…","query":"开会","wait_ms":20000}
```

每次用最新返回的 `cursor` 更新 `after_cursor`，保持同一会话和筛选条件。不要同时传入 `snapshot_ms` 或 `offset`。当 `has_more` 为真时先取完积压结果。单次最多等 30 秒，`wait_timed_out` 为真时可继续等到约定的截止时间。客户端退出后不会在后台提醒。

`coverage.capture_now` 说明当前监听是否可用。若 `coverage.cursor_anchor_missing` 为真，上次记录的位置已无法核对，可能有消息被清理。换证后请重新取得游标。

### 让不同任务分别记住进度

偶尔查聊天记录，直接用历史查询。需要「从上次日报接着总结」时，先把一组会话保存为**订阅**，再给负责这项任务的配对身份建一个**绑定**。每个绑定分别记住每个会话的进度。

例如，创建「技术讨论」订阅，选两个群。给同一个 `linux-ai` 建立 `daily` 和 `alerts` 两个绑定，Codex 用前者做日报，agy 用后者查看提醒。两个任务都能读到同一条消息，日报完成后，提醒仍然待处理。**同一身份的客户端也能访问彼此的绑定**。需要隔离数据时，请分别配对并授权。

#### 在手机上设置

**订阅列出会话来源，每个绑定单独记录处理进度。** 在「收件箱 → 订阅」左右滑动，可以在「按订阅」和「按身份」之间切换。订阅卡片顶部的铅笔用于编辑来源。下方每一行是一个绑定，行尾的数字是它的待处理消息数。

1. 打开 root 版 Manager 的 **收件箱 → 订阅 → ＋**，填写订阅名，选择群聊或联系人，点「保存」。也可以在消息列表左滑某个会话，点「订阅」，加入已有订阅或新建一份。订阅可以暂时不绑定任何身份。
2. 点订阅下的 **绑定身份**，选已配对的身份。也可以在「按身份」卡片点 **绑定订阅**，或在「远程访问 → 配对身份」点身份右侧的链环，直接选择已有订阅。
3. 核对可读会话，填写绑定名，如 `daily` 或 `项目日报`，点「绑定」。名称会提供给使用该身份的客户端，手机上的订阅标题保持本地可见。名称限 1–32 个汉字、英文字母、数字、`_` 或 `-`，首字符须为汉字、字母或数字。默认「从现在开始」，只有需要回溯时才选「含保留历史」。
4. 在电脑的 Prism Gateway 里选择路由，打开 **MCP 配置 → Codex → 默认绑定**，选 `daily`。按需勾选「总结成功后确认订阅进度」。复制到[客户端配置](#客户端配置)后重连。切到 agy 可以单独选 `alerts`。命令行仍使用 `--default-subscription`。

绑定时只能选择已有订阅。缺少授权时，点 **管理会话授权**，勾选这份订阅里要新增共享的会话。点「完成选择」回到原绑定草稿，核对后点「保存会话授权」并确认，最后点「绑定」。**授权后即可查询保留的历史和新消息**，退出绑定页也会保留已保存的授权。绑定起点只影响待处理数。

要调整来源，回到订阅卡片点铅笔。移除来源并保存会清除各绑定中这个来源的进度，保留读取授权。要让 Agent 更新进度，还需在「远程访问 → 配对身份」在「确认进度」或「按绑定设置」中允许确认，电脑路由也要开放操作端点。

之后可以直接说「看看我错过了什么」。默认只读，下一次仍会读到同一批。也可以明确说「用 daily 整理新增消息，有缺口请说明，成功后确认进度」。Gateway 只在 MCP 工具说明里提示客户端。手机不会定时启动 Agent，进度以手机服务收到并接受的确认为准。

#### 管理已有订阅

收件箱的「订阅」页可以按订阅或身份查看。数字表示当前可读范围内的待处理条数。点某个绑定可查看每个会话的进度、缺口、上次确认时间和已确认批次数。每个配对身份最多 8 个绑定，每份订阅最多 64 个来源。

| 操作 | 影响范围 |
| --- | --- |
| 点订阅标题修改来源 | 保留原有会话的进度。新来源从保存时开始。移除来源会清掉该来源在各绑定的进度。不会自动增加授权 |
| 点绑定 → 改名 | 在当前配对身份下换一个未使用的名称。保留来源、进度、暂停状态和统计。改名前取得的回执失效，需重新拉取。按 ID 导出的默认绑定继续有效 |
| 暂停、继续 | 仅影响一个绑定。暂停期间新消息继续积累 |
| 跳过积压 | 跳到确认生效时的最新位置，含确认期间到达的消息。所有共用该绑定的客户端都会受影响 |
| 重设 | 选择从现在开始或重读保留的历史。重设和跳过积压都会清零批次统计，旧回执失效 |
| 解绑 | 删除这个任务的进度，保留订阅定义、其他绑定和会话授权 |
| 删除订阅 | 删除该订阅及其全部绑定和进度，确认前会列出受影响的任务 |
| 撤销会话共享 | 在[会话详情](#查看谁能读这个会话)或「远程访问 → 配对身份」中操作。该身份立即失去对相应会话的访问 |

以上操作不会删除原消息或改变机主未读数。手机按保留策略清理历史，若待处理消息被清理会显示缺口。多个客户端同时拉取同一绑定时可能拿到相同的批次。

#### MCP 调用

工具的 `subscription` 参数接受 **`binding_id`** 或当前绑定名，例如 `daily`。长期任务优先使用 ID。绑定改名后，原 ID 仍然有效。若绑定已被删除，停止任务并让机主重新选择，避免误用后来建立的同名绑定。本地订阅标题和其他身份的绑定不会通过 MCP 下发。

| 工具 | 用途 |
| --- | --- |
| Readonly · `list_message_subscriptions` | 查看 `binding_id`、绑定名、暂停状态、可读会话 ID、待处理数和缺口 |
| Readonly · `pull_shared_messages` | 按绑定拉取最早未确认的记录。单会话用 `conversation_id`，跨会话用 `conversation_ids` |
| Act · `ack_shared_messages` | 成功处理后，用拉取返回的 `binding_id`、会话 ID 和回执确认进度。需要手机授予进度权限 |

先传 `{"subscription":"daily"}`。一个可读会话会直接返回一批消息。多个可读会话会返回 `choose_conversation`，从中选取需要的 ID。一次可以用 `conversation_ids` 传 1 至 8 个不同的 ID，`limit` 是所有会话合计的预算，默认 50 条，最多 100 条，至少给每个会话留一条。每个会话的结果在 `batches` 中分别给出，检查各自的 `has_more` 和 `coverage.gap`。

单批确认使用 `conversation_id` 和 `receipt`。多批确认使用同一个 `subscription` 和 `batches` 数组，每项只填对应的 `conversation_id` 与 `receipt`。只确认已成功处理且回执非空的批次。任何一项校验失败，整次请求都不会推进进度。断线或结果不确定时先查状态，不自动重试写入。

## 通过 MCP 操作副屏

创建副屏后，给每个工具传返回的 `display_id`。如果创建时指定了应用，或调用了 `launch_app`，先看 `launch.ready`。为真表示两次检查都确认目标应用在前台，具体按钮可能还没出现。为假时按提示调用 `wait_for`，不要重复启动应用。

需要立即看画面时，可以把启动和第一次观察合成一次调用。比如在操作端调用 `manage_virtual_display`，传入以下参数。

```json
{"op":"create","package":"com.android.deskclock","observe":"tree_or_image"}
```

`launch_app` 和 `handoff` 的 `reopen` 也支持 `observe`。省略时只启动应用。选 `tree` 只取控件树，选 `tree_or_image` 会先取控件树，在控件不足时附一张长边最多 720 像素的 JPEG。先查看返回的 `screen` 和附图。若 `launch.observation_unavailable=true`，保留这次返回的副屏编号，稍后单独读屏，避免重复启动。

下面用 Android 时钟举例，假定副屏编号为 2。控件文字和描述随应用及系统语言变化。

| 目的 | 工具与参数示例 |
| --- | --- |
| 确认应用已在前台 | 只读 `wait_for` 传 `{"display_id":2,"condition":"foreground","package":"com.android.deskclock"}` |
| 找到按钮 | 只读 `wait_for` 传 `{"display_id":2,"selector":{"desc":"Start","enabled":true},"timeout_ms":0}` |
| 点按并查看画面 | 操作端 `tap` 传 `{"display_id":2,"expected_package":"com.android.deskclock","selector":{"desc":"Start","enabled":true},"feedback":{"image":true}}` |

`wait_for` 默认等控件出现，也能等控件消失（`gone`）或与已知 `snapshot_id` 相比界面发生变化（`changed`）。默认等 3 秒，最大 15 秒，传 0 只查一次。检查返回的 `matched`。选择器可组合 `text`、`text_contains`、`desc`、`desc_contains`、`res_id`、`class_short` 和交互状态，各条件必须同时满足。

`tap` 和 `input_text` 只接受唯一、可用的选择器目标。用快照里的 `eid` 时同时传原 `snapshot_id`。控件移动或内容变化后，重新观察再操作。点击、输入、滑动和按键均可加 `"feedback": {}` 获取变化摘要，默认只读一次。遇到动画可传 `"feedback": {"wait_ms": 1200, "selector": {"desc": "Stop"}}`，等待目标控件出现。`wait_ms` 最长 2 秒。省略选择器时等待界面变化。JPEG 反馈只采样一次。若操作已执行但反馈超时或不可用，先核实状态，避免重复操作。

**输入文字**时，指定唯一的 `selector` 或 `eid`，也可以省略两者，使用该副屏上已有焦点的输入框。只允许可见、可用的非密码输入框。键盘弹出后输入框可以移动，工具仍会核对窗口、控件和输入类型。若收到 `EDITOR_CHANGED`，先重新观察。开启 `submit` 会请求输入框自身的输入法动作，应用可能只换行、移到下一项或不支持该动作。提交失败时文字可能已写入，先检查结果，避免重复输入或发送。

只要 Android 仍将输入框标为密码或声明了密码类型，即使点了「显示密码」，MCP 也会拒绝编辑，控件树会省略这个字段的文字和描述。这项保护不遮挡画面里已经显示的内容。输入密码前请使用私密接手，并在手机上完成操作。

**控件描述可能滞后。** 有些版本的时钟已经开始倒计时，按钮仍报告 `Start`。上例随点击返回一张 JPEG。若画面还在过渡，用 `get_screen_image` 再看一次，确认剩余时间是否在减少。等不到 `Stop` 时不要直接再点一次。

**网页、自绘界面和游戏**可以先调用一次 `get_screen_tree`，传 `{"display_id":2,"image_if_sparse":true}`。默认只返回控件。打开这个选项后，`tree_status` 决定是否附带一张 JPEG。

| `tree_status` | 如何继续 |
| --- | --- |
| `ready` | 有可用的编辑控件或带标识的点击目标。优先用控件操作，不附图 |
| `no_targets`、`empty` | 只有其他元素，或筛选后列表为空。检查附图 |
| `incomplete` | 返回的控件不全。检查附图，不能据此断定某个控件消失 |
| `unavailable` | Android 没提供应用根节点。只返回画面及其信息，`snapshot_id` 为空 |

图上坐标除以 `image.scale` 后取整，得到副屏原始坐标。例如缩放比例为 0.8 时，图上的 `(160, 240)` 对应 `(200, 300)`。控件与画面先后采集，若界面还在变化，请重新观察。受保护窗口和机主接手期间，Agent 也不能通过此选项获取画面。

未开启附图时，遇到 `SCREEN_TREE_UNAVAILABLE` 或 `SCREEN_TREE_INCOMPLETE` 可以按前台包名等待，或用 `get_screen_image` 单独读取该副屏。助手不会改读手机主屏。

**输入框看得见却无法输入时**，先看错误码。服务会在原窗口里复查一次 Android 提供的完整控件树。空列表无法证明点中了输入框。

- `NO_FOCUSED_EDITOR` 表示当前没有可验证的焦点输入框。若能看到可编辑控件，可以用它的 `eid` 或唯一选择器指定目标。
- `EDITOR_TREE_UNAVAILABLE` 表示 Android 没有提供可核验的窗口控件树。本次没有写入文字。请停止重复点击。支持手机审批时，按错误中 `handoff` 给出的参数[请机主在主屏输入](#请机主接手)。截图里的光标也无法替代焦点校验。

`input_text` 直接对已核验的编辑控件写入文字，无需等待软键盘弹出。在[已测试的 Android 17 设备](HANDOFF.md#android-17-真机验收)上，QQ 在主屏和副屏都提供了可核验的输入框。微信在主屏能用键盘打字，但主屏和副屏都没有提供 MCP 可核验的编辑控件。遇到后一种情况，已配对的 Agent 可以[请机主接手](#请机主接手)。切回副屏前先确认手机上的操作结果，避免重复发送。

**按坐标操作**时，如截图或控件树带有 `layout_id`，把它原样传给这次 `tap` 或 `swipe`。副屏实际分辨率或密度变化后，缺少标识或使用旧标识会收到 `LAYOUT_CHANGED`。请重新观察并计算坐标。

**双击**用一次 `tap`，传 `"count":2`。例如 `{"display_id":2,"selector":{"desc":"预览图片"},"count":2}`。也支持 `eid` 和原始坐标。省略 `count` 默认单击。双击不能同时指定 `long_press_ms`，在 `batch` 里同样只占一步。

手机会在同一位置完成两次按下和抬起。若第一击后应用切走、机主接管或第二击已经太迟，服务会中断双击。收到 `GESTURE_INTERRUPTED` 时，第一击可能已经生效，请先看画面。是否支持双击由应用决定，有些控件会把双击当成两次单击。

**连续拖动**用一次 `swipe`。例如在 720 × 1280 的副屏上，先按住 320 毫秒，再左右往返两次，最后才松手。下面的坐标仅用于演示。

```json
{
  "display_id": 2,
  "x1": 130, "y1": 780,
  "via": [{"x": 600, "y": 790}, {"x": 130, "y": 795}, {"x": 590, "y": 805}],
  "x2": 130, "y2": 810,
  "hold_ms": 320, "duration_ms": 1650
}
```

- `via` 最多放 32 个中间点。默认按距离分配时间。需要变速时，给每个中间点都加上从按下算起的到达时间，如 `{"x":600,"y":790,"at_ms":650}`。从起点停留结束到终点，每段至少留 8 毫秒。
- 连续手势的总时长为 120 至 4500 毫秒，默认 300 毫秒，包含 `hold_ms`。省略中间点和起点停留，原来的直线滑动调用仍然有效。`batch` 里也能把整条路径作为一步。
- 在需要确认的应用里，机主一次审批整条路径。断线、机主接管或目标变化时，服务会尝试取消触摸。遇到 `GESTURE_INTERRUPTED` 先检查画面，已发生的动作不会回滚。

**多人同时操作**时，手机服务按副屏裁决。机主在审批期间接管，即使随后释放，旧操作也会失效。已经交给 Android 的动作可能完成。遇到 `HUMAN_ACTIVE_YIELD` 或 `VD_HUMAN_LOCKED` 请等待机主放手。遇到 `INPUT_BUSY` 或 `DISPLAY_CHANGED` 请重新读取画面。单步操作失败时可查看错误数据中的 `next` 和 `uncertain`，不要自动重试。

### 批量操作与接手

操作端 `batch` 在同一个副屏和应用内依次执行 1 至 8 步。每一步都要通过权限、限速和安全检查。每步可选择点击、滑动、输入或按键。批量操作不接受单步反馈。下面的示例在笔记应用中打开搜索框并输入文字。

```json
{"display_id":2,"expected_package":"com.example.notes","steps":[
  {"op":"tap","selector":{"res_id":"search"},"settle_ms":300},
  {"op":"input_text","selector":{"editable":true},"text":"周末"}
]}
```

遇错即停。检查 `completed` 和从 1 起算的 `stopped_at`，已完成的步骤不会回滚。若 `uncertain` 为真，先观察结果，切勿自动重放。

### 请机主接手

登录、验证或手动输入需要机主帮忙时，Agent 可以向 root 版棱镜管理发一次请求。请同时更新手机上的 daemon 和棱镜管理。非 root 模式下，由机主直接在手机上处理。

**如果气泡里无法打字**

先在原对话中说清楚要填好草稿，还是要在手机上完成发送。请求只接受副屏编号和预设的原因，通知不会显示密码、验证码、聊天正文或收件人。

1. 在手机通知上核对请求方，55 秒内点 **接手**。请先接手，再从手机桌面打开原应用。主屏输入全程私密，通知没有「保持投屏」选项。
2. 在主屏确认当前页面，完成输入。应用移到主屏时，原气泡会消失，接手通知会更新。Agent 继续等待，看不到主屏。
3. 隐藏私密内容，回手机桌面，在最新通知上点 **交还副屏 / Hand back**。应用还在主屏显示时会拒绝交还，回桌面后可以再点。通知不可用时，也可以在棱镜管理的请求卡片上交还。

**如果可以在气泡里完成**

接手后直接操作气泡，完成后回到原应用的普通页面，再从通知交还。接手默认私密。普通气泡接手还可以选择「接手并保持投屏」。只有手机通知和已打开的投屏窗口显示的 **6 位核对码一致**，才选择这一项。原窗口只能观看，Agent 仍无法读屏和操作。投屏断线后许可失效。处理登录、密码或验证码时请用私密接手。

**给 MCP 客户端**

- 需要主屏输入时，在操作端调用一次 `handoff`，例如 `{"op":"request_help","display_id":2,"reason":"main_screen_input"}`。气泡协助可选 `manual_input`、`login` 或 `verification`。
- 原样使用结果里的 `handoff` 参数继续调用，包括 `request_id`。`wait` 默认等 20 秒，最多 30 秒。只要状态是 `help_requested` 或 `owner_assisting`，继续等。`wait_timed_out` 只结束本轮等待。机主接手后没有倒计时。划掉通知、断开连接都不会交还副屏。
- 收到 `last_help=returned` 后，若 `next=handoff_reopen`，按返回的副屏编号和 `closed_at_ms` 调用一次 `reopen`，改用新的 `display_id`。若原副屏仍在，沿用原编号。遇到 `next=stop`、拒绝、过期或取消时停止。
- 重开后先看 `launch.ready`。若为 `false`，在只读端调用 `wait_for`，把 `condition` 设为 `foreground`，`display_id` 设为新编号，`package` 取自 `launch.package`。不要再次调用 `reopen` 或重复启动应用。
- 重开时可加 `"observe":"tree_or_image"`。若 `next=verify_owner_result`，直接核对新副屏返回的控件或附图。若只确认了前台或只拿到空树，先用 `get_screen_tree(image_if_sparse=true)` 或 `get_screen_image` 读屏，否则输入会收到 `SCREEN_REFRESH_REQUIRED`。
- **交还后先核对结果。** 看到已发送的消息就停止。若机主仅写好了草稿，必须有明确的发送指令，并确认收件人、草稿和发送按钮都正确，才能按原审批策略点一次发送。用 `feedback.image=true` 核对结果。无法确定是否发出时，请先询问机主。
- 可用 `{"op":"status","display_id":2}` 立即查看状态。只有发起连接可用 `cancel_help` 和原 `request_id` 取消尚未接受的请求。daemon 不会替已经退出的 Agent 执行操作。Gateway 报 `UPSTREAM_INTERRUPTED` 且 `uncertain=true` 时，先核实结果，不要自动重发。

**机主直接打开应用**也会使气泡消失。没有接手请求时，`on_phone` 仅表示应用被移到手机。等机主允许恢复并离开该应用，确认 `can_reopen=true` 后，才可用旧编号和 `closed_at_ms` 重新打开。只有该身份最近关闭的副屏可以恢复，且该身份不能有其他活动副屏。

## 权限和数据

- `phone-readonly` 提供该身份名下副屏的界面树、条件等待、截图和 `phone://status`。`phone-act` 提供副屏管理、点击、滑动、按键、输入、启动应用、滚动阅读、批量操作和接手恢复。手机最多同时运行三个副屏，同名副屏也按证书身份区分。
- 每个远程身份都需手机签发证书。远程客户端无权读取主屏、剪贴板、未授权的通知或采集规则，也不能暂停整台手机的服务。机主可[逐个共享捕获会话](#让-agent-总结捕获消息)。主人可以在 Manager 统一管理。Agent 不能签发证书或批准自己的续期。
- 电脑和手机使用 TLS 1.3 双向认证并核对双方叶证书的 SHA-384 指纹。Act 请求另有绑定当前连接的签名。手机的 root 权限和管理员 ADB 连接都属于信任边界。
- 守护进程对 SQLite 中的事件内容加密，搜索索引驻留内存。部分元数据仍可见。Agent 只能读取已共享会话中的脱敏通知，Manager 可显示真实发送人。Capture 无法立即投递的分享由 Android Keystore 保护，最多 100 条、1 MiB，读取时清理超过 7 天的记录。

## 更新已有设备

升级到支持独立订阅的版本时，旧订阅各自转为一份定义和一个同名绑定。不同身份的同名订阅不会合并。已确认批次数从升级后开始统计。新版第一次保存进度、修改订阅或写入清理缺口时会更新加密的订阅记录。旧版 daemon 无法读取新格式，避免直接降级。

升级到稳定绑定 ID 时，先更新手机 daemon，再更新 Gateway。保留现有配对、进度和绑定名。项目里按名称指定的默认绑定需要[重新导出一次](#客户端配置)。

已有手机签发证书的身份可保留现有配对。更新顺序为手机服务和 Manager、电脑 Gateway、重新连接 MCP 客户端。旧的电脑签发机主证书已停用，无法直接接入，需按[首次安装](#首次安装)在新服务上登记独立身份。安装程序不会覆盖已有的证书目录。

1. 先备份仓库 `.cache/` 中三组 `*_release_key.pem` 和配套的 `*_release_cert.der`、`*_release_pub.der`。构建脚本遇到缺失的密钥会生成新签名。请勿把它们提交到 Git。
2. 从旧版单体棱镜升级前，先同步积压的分享。新 Capture 使用独立身份，无法读取旧应用的加密队列。更新后把通知使用权移交给 Capture。
3. 重新构建并检查 APK，保存副屏中未完成的工作。运行 `./target/release/phone-mcp-ctl deploy --mode root` 更新应用、守护进程和独立 DEX。重启会中断副屏。用 `./target/release/phone-mcp-ctl status --mode root` 确认状态，再按需开启锁屏副屏。

<details>
<summary>有意更换 Android 应用签名</summary>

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

</details>

## 非 root 安装

两种模式都支持按配对身份隔离副屏、手机气泡和按规则采集通知。非 root 版的守护进程以 Android shell 身份运行。请只向可信电脑和应用授予 ADB 或 Shizuku 权限，它们能访问 shell 的数据目录。

| 功能 | root 版 | 非 root 版 |
| --- | --- | --- |
| 手机重启后 | 由 `service.d` 自动启动 | 在 Manager 通过 Shizuku 启动，或用 ADB 前台运行 |
| 管理配对身份 | Manager 或管理电脑 | 管理电脑执行 `agent … --mode shell` |
| 操作确认 | 机主在手机上审批，可让指定应用的普通操作免确认 | 普通操作按应用范围执行，敏感操作用 MCP 客户端的显式确认。客户端不支持或未同意时拒绝 |
| 连接方式 | ADB、隧道或手动开启局域网，可选自动发现 | 默认 ADB 转发，Manager 无扫码和局域网开关 |

两种模式的远程连接都使用手机为每个身份签发的证书。区别在于手机如何验证管理操作。root 服务可以核验 Manager 的安装签名和进程身份。非 root 服务和 ADB、Shizuku 共用 Android shell 的权限边界，当前只允许本地配对的组件使用有限的管理接口，没有开放手机审批。客户端的工具确认由客户端控制，不能证明手机主人已同意。需要机主在手机上把关时请选择 root 版。

**请先确认设备。** 两种版本使用相同的三个包名，无法并存。部署工具在安装前检查版本，发现冲突就会停止。`--replace-flavor` 仅供有意切换时使用，不负责停止另一版服务或迁移数据。

### 1. 部署并登记第一台电脑

完成[构建](#1-构建-linux-工具和手机组件)后，连接一台已允许 USB 调试的 ARM64 手机。先用 `adb shell id -u` 确认返回 `2000`。以下命令用于全新安装，已有证书时跳过 `agent init`。同一个 Agent 重连时直接复用原配置。

```bash
ctl=./target/release/phone-mcp-ctl
profile="$HOME/.config/phone-mcp/agents/shell-office"
"$ctl" deploy --mode shell
"$ctl" agent init --mode shell
"$ctl" --pki-dir "$profile/pki" agent enroll --mode shell --name shell-office
```

### 2. 配对手机上的三个组件

解锁手机，在 Prism Manager 的「设置 → 管理端配对」点「复制配对码」，随即在电脑执行下面一条命令。无需把配对码粘贴到终端或发给他人。

```bash
"$ctl" shell-pair
```

Manager 的配对码在手机上从剪贴板导入，Capture 和 Display 各自提供独立密钥。若工具提示剪贴板未清空，请手动清除。重复执行会保留已有配对。重装某个组件或重置其密钥后，只需指定对应的 `--peer bridge`、`--peer capture` 或 `--peer vdhost` 重新配对。重配 Manager 前要先复制新码。

### 3. 启动并检查

用无线调试或 ADB 启动 Shizuku，保持其运行身份为 shell。在 Manager「设置 → Shizuku」点「授权 Shizuku」，允许后点「启动手机服务」。等到 Manager 显示在线。手机重启后重新启动 Shizuku 和手机服务即可，配对和证书会保留。

也可以不装 Shizuku，在单独的终端前台运行以下命令并保持连接。

```bash
adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode shell serve
```

运行 `"$ctl" status --mode shell` 检查服务、证书和配对。要采集通知，给 Prism Capture 开启通知使用权，在收件箱设置采集规则。要在手机上看副屏，允许 Prism Display 发送通知和显示气泡，并在 Manager「远程访问」打开气泡。

接下来按[连接客户端](#连接客户端)配置 Gateway，使用刚生成的 `$profile/proxy.toml`。Shizuku 负责在手机上启动服务。使用 ADB 转发的 Gateway 仍需保持 ADB 连接。

### 限制应用范围

例如，只允许这台电脑使用下列包名的计算器。先从本地 Act 证书取得当前指纹。

```bash
pin=$(openssl x509 -in "$profile/pki/client-act-cert.pem" -outform DER | sha384sum | cut -d' ' -f1)
"$ctl" agent policy --mode shell --name shell-office --sha384 "$pin" --package com.android.calculator2
```

`--package` 可重复。`--no-apps` 禁止全部应用，`--all-apps` 恢复全局范围。每次都会重设该身份的续期许可，需要保留时加 `--auto-renew`。

## 模拟器测试

没有备用手机时，可以在 Linux x86_64 上启动一台临时 Android 16 设备。模拟器给 Android 分配 3 GiB 内存。需要当前账号能读写 `/dev/kvm`，并准备好[构建工具](#1-构建-linux-工具和手机组件)、`curl`、`unzip`、`flock` 和 `strip`。无需图形桌面或 Android Studio。

```bash
./scripts/test-emulator.sh
```

首次运行会给当前 Rust 工具链补齐 x86_64 musl 目标。缺少 `cargo-zigbuild` 时，脚本会把它安装到测试缓存。Google 模拟器、AOSP 镜像和 Shizuku 安装包共需下载约 1.2 GB，脚本会核对这三个文件的 SHA-256。

脚本在空白模拟器里初始化手机签发服务，给临时 Agent 分配独立身份，在自己的副屏执行测试。

手势测试检查整段触摸是否连续、错误路径是否在批量操作开始前被拒绝，以及断开连接后触摸是否取消。输入法测试用两个零权限应用同时打开主屏和副屏输入框，核对系统键盘正在服务哪一个窗口。再用 Android 自带的模拟显示器对照，检查切换焦点时键盘是否跟随。

这些测试应用用一次性密钥签名。只有气泡布局测试会临时切到空白测试键盘。它只改变高度，没有输入按键，也不读取文字。测试结束后恢复原输入法并卸载测试应用。

随后脚本在同一设备上安装三个非 root 组件，测试配对、Shizuku 授权、通知筛选、锁屏、副屏截图与气泡、批量中断、主屏接手和两个配对身份的隔离与撤销。随后冷启动同一台模拟器，重新启动 Shizuku 和服务，检查原有配对和收件箱计数。测试只使用模拟通知。手机的应用范围和锁屏检查照常生效。

每次测试在 `target/emulator-reports/` 下单独生成 JSON 报告和截图。退出后清理临时设备、证书和转发。下载文件、SDK 和构建缓存位于 `target/emulator-cache-<UID>/`，约占 8 GB。代码没有改动时，加 `--skip-build` 可复用上次构建，仍会从空白设备开始。

**单独测主屏交还**可运行 `./scripts/test-emulator.sh --chat`。默认脚本在新模拟器里核对可用的 MCP 工具，通过 Manager 通知批准离线测试应用的 10 分钟会话。随后分别模拟机主已发送和只留草稿，检查交还后重开应用、回执、重复发送及副屏清理。此项只在终端显示统计，不输出画面、消息内容或回执。

要观察真实客户端自己选择工具的过程，可在上面这条命令后加 `--client codex` 或 `--client agy`。这会使用本机登录和模型额度，把模拟任务和模拟画面交给所选模型。运行目录、配对和 Gateway 路由均为临时创建，应用范围只含离线测试应用。客户端的隐私和记录设置仍然适用。

测试脚本只在这次 `codex exec` 进程里为随机路由的 `tap` 设置[单工具审批](https://developers.openai.com/codex/config-reference/)。agy 测试只响应本次模拟路由中已列出的工具，每次只允许当前调用。两种测试均不写入现有客户端配置。

<details>
<summary>其他运行方式</summary>

- `backup-master-key` 只备份加密后的数据库主密钥，恢复事件还需要数据库文件。
- 本机 HTTP 接入使用 `phone-mcp-proxy serve --help`。仅允许回环监听，`--token-file` 需要当前用户私有的令牌文件，内容为 32 个随机字节编码成的 64 个十六进制字符。每次请求带 Bearer 令牌并使用实际监听地址和端口，携带 `Origin` 的请求会被拒绝。
- macOS 构建入口为 `./scripts/build-mac.sh` 和 `./scripts/build-view.sh`。平台限制和完整测试命令见 [AGENTS.md](AGENTS.md)。

</details>

许可协议为 MIT。
