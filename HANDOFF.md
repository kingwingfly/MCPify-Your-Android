# 开发交接 · 0.1.0

记录日期为 2026-12-27。运行方法见 [README](README.md)，构建、测试命令和合并要求见 [AGENTS](AGENTS.md)。

## 现在可以用什么

- Linux [常驻 Gateway](README.md#常驻-gateway) 可由桌面或 SSH 登录启动。每条路由绑定一个手机 Agent 和一个本地 UID。客户端用 `connect` 接入，默认只读，操作端点需显式开启。两端都校验内核 UID，同一 UID 的所有进程都能接入已授权路由。不同连接的 MCP 会话、TLS 和桌面操作授权各自独立。每条路由最多八个连接，每个连接最多 32 个并发请求，单行输入上限 4 MiB。
- ADB 路由按需分配独立端口，重连时核对并修复丢失的转发。直连支持本机隧道和私有 IPv4。手机断线后可在原 MCP 客户端上恢复会话。操作请求结果不明时先核对手机状态，Gateway 不自动重发。配置或凭据更新后需重启服务和对应客户端。
- 默认无窗口，旧配对保留 Zenity 和 polkit 授权。开启 `--preview` 后，同一路由的操作会话共用一个按需启动的 GPUI 窗口，支持 Wayland 和 X11。关闭投屏不会停止 Gateway。旧 Python 共享脚本已移除，现有 `desktop-client.uid` 继续生效。用 `gateway --print-for` 更新客户端命令。临时测试 `--mcp-for` 也使用手机签发的受限身份和 Rust Gateway。
- [GPUI 面板](README.md#gpui-管理面板) 与投屏共用可选的 `phone-mcp-view` 可执行文件。面板使用单独的桌面账号 Unix socket。Gateway 通过独立只读会话检查每个身份可见的状态，ADB 路由仅在完成手机认证后补充电量。暂停会断开现有连接，在路由配置目录保存 `desktop-paused`，重启后仍拒绝接入。暂停只影响本机 Gateway，投屏可由桌面用户手动开启和关闭。
- [Linux 安装包](README.md#linux-安装包)包括 CLI、Gateway、polkit 授权定义、配置示例和用户服务，面板与投屏可选。桌面用户明确启用 `phone-mcp-gateway.service` 后，它由用户的 `default.target` 启动，读取 `%E/phone-mcp/gateway.toml`，默认只读、无窗口。
- 手机本地签发每个 Agent 的只读和操作证书。两张证书指向同一个身份，副屏、事件、图标、输入和接手记录都按归属过滤。最多三个副屏。所有人仍共用手机上的应用数据。手机主人可在 root 版 Manager 查看、批准、拒绝和撤销 Agent。管理 ADB 上的 `agent approve` 和 `agent enroll` 仍有直接签发权。
- 主屏接手时停止副屏视频并移除气泡。用户离开主屏应用后可从 GPUI 重新打开。切换锁屏策略会重建合适的副屏。锁屏许可每次服务启动默认关闭，全局暂停状态持久化。
- Manager 只做管理。Capture 负责系统通知、分享和自身电池状态，Display 负责副屏交互。规则、是否清除通知、脱敏和加密存储都由 daemon 决定。root 服务按三个独立的 APK 签名指纹验证身份，必须保留配套的独立 DEX。
- root daemon 用 inotify 监听 Manager 的 `bridge.sock` 创建事件，保留定时重试和每次连接的签名核验。一次性 `PeerIdentity` 输出完整结果后主动退出。更新启动逻辑时需同时部署 `shell_helper.dex`。Manager 通过一次 `get_status` 取得总览统计和检查结果，未收到结果时不计为失败。只有 Manager 能从该接口读取未读数。
- 收件箱由 daemon 按会话聚合，Manager 自动读取全部摘要和所选会话的历史。WebView 同时挂载最多 72 个会话条目或 144 条消息。纯追加时按 `after_id` 取新增部分。选中会话的完整记录仍缓存在页面内存中。可筛选联系人、群组、关键词和本地收录日期，设置保留天数和条数。置顶只在 Manager 本地保存不含联系人名称的会话标识。按会话删除使用同一标识，覆盖该会话所有记录。更新这两部分时要同时部署 daemon 和 Manager。

## 授权与续期

- 新版 root Manager 为新申请默认选中手机确认。旧身份和管理 CLI 默认保留电脑确认，旧版 Manager 修改应用范围时也要保留已有审批策略。仅限读取阻断 Act 和内部副屏请求。自动操作需要明确列出至少一个应用。仅新版 Linux Gateway 在同一条 Act mTLS 连接的 `HEAD /internal/agent/approval` 返回肯定答复时省去电脑弹窗。旧版 daemon 或普通代理继续要求本地授权。
- 手机确认授权绑定当前 TLS 连接和 MCP 会话，固定 10 分钟。手动控制 GPUI 单独授权。命中敏感操作规则时必须进入 Manager 确认，提示只含程序包、坐标、命中的规则关键词或输入长度等摘要。每个身份只能有一项待办，最多 16 项，55 秒后失效。断开、暂停、撤销、超时后重新申请。daemon 在解锁检查后持 PKI 锁比对 Act 指纹与当前策略，拒绝过期或重复决定。
- Root Manager 仅声明发送通知权限。daemon 通过无参显式广播唤醒私有接收器，通过加密 IPC 推送队列。普通会话通知可直接允许或拒绝，投屏控制和敏感操作只允许查看或拒绝。关闭通知仍可从 Manager 处理。通知读取仍由 Capture 独占。仅向可信应用授予 Android 通知读取权。
- Arch 从 0.1.0-2 升级需执行 `systemctl --user reenable phone-mcp-gateway.service` 后重启用户服务。用户服务按需从本账号的 systemd 用户管理器取得显示变量。只有需要退出最后的登录会话后继续运行才需考虑 linger。详见 [SSH 使用说明](README.md#从-ssh-使用-agent)。

- `agent submit` 将申请放入手机 PKI 私有目录。Manager 展示名称、摘要、到期时间、授权和运行状态，不接收 CA 私钥或证书包。解锁后，`decide_agent` 让独立管理子进程持锁核对申请或当前 Act 指纹。`agent collect` 仅返回与当前授权匹配的公开证书。
- 客户端续期复用两把私钥和首次登记的副屏归属。`agent_id` 始终绑定当前 Act 证书，`enrollment_id` 在续期后保留初始归属。按 `scope()` 过滤副屏，按当前两张证书指纹和有效期认证。旧授权文件兼容读取，首次续期后补齐过期时间。
- root Manager 还支持 `agent pair`。链接 180 秒有效，手机确认后主动连接电脑的临时地址，先交换认证过的临时公开锚点，在双向 TLS 内按二维码上的摘要验证申请。电脑需核对手机服务端指纹。机主同意后只监听选中的局域网私有地址，重启默认关闭。隧道流程仍可用。
- `AgentPolicy` 绑定同一身份的两张证书。应用列表为空时禁止全部应用，缺省沿用全局限制。权限变更后旧连接失效，代理可以用有效证书重连，读写和视频仍需检查权限。Manager 每五秒刷新当前设备活动，编辑中暂停。最近活动仅在运行期间保留。
- 客户端证书到期前 7 天，已获机主预授权的设备可通过 `agent sync` 走签名 Act 路由续期。单配置代理直连局域网时在启动阶段检查。Gateway 另需在对应路由设置 `auto_renew = true`。启动时及空闲期间每小时检查，活跃会话和投屏占用期间推迟。USB 使用该路由的临时转发端口，保留原地址和证书指纹。结果不明时通过 `pki/renewal.pending` 阻止重发。管理 ADB 的 `agent renew --if-due` 仍可用。服务端轮换需各电脑核对指纹后执行 `agent trust-server`。见 [README](README.md#证书续期)。
- 非 root 模式通过 `agent ... --mode shell` 管理授权，不开放 Manager 的权限管理 IPC。Display 与 Capture 各自的配对密钥由设备端 `import-noroot-key --from-provider` 导入。Manager 的配对密钥仍使用剪贴板。

## 密码学与安全实现审查

检查范围包括身份、密钥文件、日志、授权和协议互操作。未评估密码算法本身的强度，未做渗透测试或合规认证。

| 检查项 | 结果和处理 |
| --- | --- |
| TLS 和请求签名 | `phone-mcp-core/src/pqc.rs` 固定 TLS 1.3、`SECP384R1MLKEM1024`、`TLS13_AES_256_GCM_SHA384` 和 ML-DSA-87 双向证书。原调用方都传了服务端指纹，构造函数仍允许省略。已把该参数改为必填的 `[u8; 48]`，保留证书链、名称和有效期校验。Act 签名绑定连接，测试覆盖指纹错误和重放拒绝 |
| 密钥写入 | 原写入使用固定临时文件名，还会改动已有导出目录权限。现在同目录创建独立临时文件，同步后原子替换，失败自动清理。Unix 新目录 `0700`、文件 `0600`，服务启动使用 `umask 077` |
| 日志和状态 | 移除 TLS 导出值前缀、MCP 会话 ID、上游错误正文和备份密钥摘要的日志输出。`status` 读取 CA 公共证书即可，解析失败时不回显原始健康文件。去掉含密钥类型的自动 Debug，读取私钥时使用 `Zeroizing` |
| 授权 | 只读证书不能使用 Act 或副屏控制路由。已测试同名副屏隔离、角色配对、会话内撤销和本地 HTTP 认证。Manager、Capture、Display 的命令范围由 `UiRpcCmd::allowed_for` 和消息类型共同限制 |
| 数据 | 事件内容加密，SQLite 并非整库加密。内存检索使用与 MCP 一致的假名字段。存储失败保留系统通知。分享队列使用 Android Keystore |

已配对的客户端可以保留原配置。备份文件格式不变。算法与证书格式可查 [FIPS 203](https://csrc.nist.gov/pubs/fips/203/final)、[FIPS 204](https://csrc.nist.gov/pubs/fips/204/final) 和 [RFC 9881](https://www.rfc-editor.org/rfc/rfc9881.html)。

### 依赖检查

使用 [RustSec 2026-12-24 快照](https://github.com/RustSec/advisory-db/tree/bc59f0e1a3b483937cc168f612e1fee83e0216ec) 的 `patched` 和 `unaffected` 版本范围，本地比对两份 Cargo.lock 中 752 个去重的 crates.io 包和版本组合。未命中有效的漏洞公告，命中 6 条停止维护提醒。范围只覆盖这份公告库和 Rust 依赖，未覆盖系统 FFmpeg、Android 系统库及容器镜像。

- daemon 和 Linux 工具通过 rmcp、schemars 等引入 [chrono](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)。
- Linux GPUI 的字体和桌面集成依赖引入 [ttf-parser](https://rustsec.org/advisories/RUSTSEC-2026-0192.html)、[zbus_names](https://rustsec.org/advisories/RUSTSEC-2026-0371.html)、[zvariant](https://rustsec.org/advisories/RUSTSEC-2026-0370.html) 和 [zvariant_derive](https://rustsec.org/advisories/RUSTSEC-2026-0372.html)。
- [paste](https://rustsec.org/advisories/RUSTSEC-2024-0436.html) 出现在查看器锁文件中，未进入这次 Linux 或 Android 的常规和构建依赖树。以上均为间接依赖，暂未强制替换。

## 验证记录

| 环境 | 本轮结果 |
| --- | --- |
| Linux x86_64 | Rust 工作区通过 141 项，5 项默认忽略。另行通过二维码、两项签名续期集成测试及 18 项 GPUI 测试。续期覆盖预授权拒绝、待确认标记、临时端口及只读路由自动换证。代理和 GPUI 的 Clippy、Linux 发布构建和动态库检查通过。ARM64 静态构建通过 |
| Linux 安装包 | Arch 0.1.0-3 桌面版、通用桌面版和通用无窗口版均核对内容、权限、用户服务语法，在隔离根目录验证启用、停用和双服务回环测试。桌面入口通过 desktop-file-validate。已从 Arch 0.1.0-2 升级到 0.1.0-3，系统中的代理、CLI、面板和用户服务文件与发布构建逐字节一致，Gateway 在账号的 systemd 用户服务中运行。未开启 linger，未注销图形桌面或最后一次 SSH 登录 |
| Gateway 回环测试 | `scripts/test-gateway.py` 使用两个独立 daemon、四个身份配置。覆盖按 UID 导出、拒绝冒用、只读和操作并发、大输入和连接数限制、第二台离线启动、单台中断与原客户端恢复、退出清理。面板验证了断开、按路由暂停和恢复、全部暂停及重启后仍保持暂停。另在无 DISPLAY、WAYLAND_DISPLAY 的测试中核验自动操作、手机待办、只读和旧版授权。在无桌面的真实 systemd 用户服务中用临时凭据验证。Zellij 客户端退出后，后台任务成功查询副屏列表。旧身份在无桌面时被拒绝，手机确认模式无人审批时约 55 秒超时。未使用两台实体手机 |
| Linux GPUI 面板 | Xvfb 下以发布版连接临时 Gateway，点击暂停后连接数由 2 降至 0，恢复后可接入，关闭面板保留服务。中英文布局、离线状态和缩放已检查。带副屏的界面使用模拟数据，投屏子进程生命周期有独立测试。用户确认升级后面板可以打开。尚未验证从新面板在 GNOME Wayland 上打开真实手机副屏 |
| Android 构建 | 移除 37 个无引用编译桩，把 27 对相同桩合并到 `android-common/stubs`。清理编译桩前后六个 APK 和独立 DEX 逐字节一致。随后更新 Manager 授权页和通知接收器。Agent 列表展示已生效的模式，底部面板直接选择授权方式、显示未保存状态和固定保存按钮。中文和英文的明暗主题通过浏览器模拟验证。通知按钮的单次授权、过期回调和敏感操作限制通过测试。v2/v3 签名、中英文名称、权限、Java 和 Manager 界面逻辑检查通过 |
| ADB 隔离实例 | `scripts/test-adb-linux.py` 和 `--agents` 通过。覆盖签名暂停和恢复、本机 HTTP、会话撤销、双 Agent 隔离，以及提交、审批、取回、按期跳过与主动续期。新证书能接回原副屏，旧连接失效。临时服务上更换服务端指纹后重连成功。收紧权限后，原代理及新进程都收到 `APP_NOT_ALLOWED`，没有创建副屏。无窗口共享两次握手通过。临时数据已清理 |
| Gateway 真机 ADB | 解锁时通过 `--agents`，两个临时 Agent 各自只看到自己的同名副屏。锁屏后复跑被拒绝创建副屏，单独的 `--gateway-only` 通过，两条路由的面板均收到状态和电量，本次锁屏时副屏列表为空。删除一条测试转发后，下次连接自动恢复，退出时原有转发未变。Android 窗口安全测试通过。计算器副屏重建专项测试因手机锁定未通过解锁前置检查 |
| Gateway 正式跨账号连接 | 客户端经安装后的 `connect` 同时接入桌面账号的两条端点。只读发现 2 个工具，操作发现 7 个工具，均未开放收件箱。桌面授权后用操作端点启动计算器，只读端点确认副屏归属和前台应用，按 ID 关闭本次副屏后原列表不变。用 `codex mcp list` 核对项目级配置，仅本仓库和子目录可发现两个服务 |
| Manager 连接状态 | 真机上通过项目只读端点建立 MCP 连接，Agent 从 `Idle` 切到 `Connected`，断开后回到 `Idle`。两种状态均与图标和箭头垂直居中。顶部 `Online` 始终反映 Manager 与 daemon 的连接 |
| Manager 手势 | Android 17 真机验证了从授权卡片把手、标题和正文下拉关闭，短拖回弹，导航栏左右滑及连续四轮短距离快滑开关。同距离慢拖保持关闭。Chromium 触摸测试验证了正文滚到顶部后继续下拉关闭。两种 APK 的页面测试覆盖确认框下滑取消、保留底层草稿、滚动锁和会话侧滑 |
| 手机通知实测 | 机主在新授权面板将旧身份切换到手机确认。用项目的跨 UID Gateway 连接仅查询副屏列表，Manager 通知从 0 增至 1。机主通过通知允许后第一次请求耗时 4.83 秒，同一连接第二次为 0.05 秒，通知数回到 0。全新连接再次请求，机主点拒绝后 1.87 秒返回 `PHONE_APPROVAL_DECLINED`，未沿用前一授权。未启动应用，也未触发 WebView 中的审批动作。此时 GNOME 在线，另在无图形环境用独立服务测试了超时和自动操作 |
| Codex 连接 | 旧连接器把客户端首次 `server/discover` 直接转给使用会话的服务端，触发 `-32020`。新版连接器和 stdio 桥本地返回 `-32601`，客户端回退到 `initialize`。通过 Codex app-server 的临时项目会话核对两个端点，得到 2 和 7 个工具，未调用手机工具。升级后确认桌面管理和两个 MCP 监听均已就绪。项目级配置已切回系统安装的 `/usr/bin/phone-mcp-proxy`，直接使用项目配置的临时会话再次发现 2 个只读工具和 7 个操作工具 |
| Android 17 正式服务 | 本轮覆盖更新 daemon、独立 DEX 和 Manager，授予 Manager 发送通知权限。部署前后校验 CA、服务端证书、配对名单、Capture 和 Display 文件一致，核验仅监听 `127.0.0.1:8765`。后台显式唤醒 Manager 后三个组件和通知监听均重连。重启关闭锁屏副屏许可，最终核验时锁屏副屏与气泡均已启用。跨账号连接可发现 2 个只读和 7 个操作工具 |

同一台手机从 Manager 启动 IPC 到首个 `get_status` 完成，旧版一次为 1601 毫秒。更新后四次冷启动为 419、346、378、454 毫秒。该时间不包含 Android 创建应用进程和最终绘制。两种 APK 的内置页面已用模拟数据验证未连接、检查中、重试、过期响应、Capture 延迟上报和四季昼夜场景。

手机审批测试在隔离实例上调用与 Manager 相同的本地管理命令。扫码测试在 Linux 回环地址解码真实 SVG，用生产配对握手和模拟手机签发验证本地凭据安装。签名续期使用独立的临时 daemon 和一天有效期的模拟证书，覆盖机主未授权、主动授权和续期后跳过。正式机未开放局域网，实际扫码器和跨设备 Wi-Fi 路径未验证。

浏览器使用两种 APK 的内置页面，覆盖中英文授权、权限编辑、主题、手势、置顶、删除确认、日期与分组筛选、存储设置、一万条记录的首尾跳转和增量更新。模拟通知包含带独立时间戳的消息及滚动多行摘要。未读取真实聊天，也未测量聊天应用的实际漏收率。

此前在 Android 17 和 GNOME Wayland 上确认过系统亮色、导航抽屉和会话手势、窗口移动、计算器气泡、锁屏开关连续切换、主屏接手和手动恢复。Capture 电池策略变更时，Manager 检查结果从 4/4 变为 3/4，恢复后回到 4/4。本轮没有重做桌面人工交互、完整无 root 安装、macOS 或 Windows 验证。

## 下一步

1. **手机授权回归。** 在登录前启动 Gateway，验证 SSH 断开、全部用户注销和重新登录 GNOME 后的授权与投屏。覆盖通知禁用、锁屏、通知超时与手动控制投屏时的独立确认。
2. **非 root 验证。** 安排专用非 root 设备验证完整 APK、Shizuku 和气泡链路。
3. **依赖维护。** 跟踪 rmcp、schemars、GPUI 的上游更新，给两份锁文件加入定期 RustSec 检查。升级后复测 Linux 原生窗口、无头代理和 ARM64 构建。
4. **发布前回归。** 用实际设备验证 Keystore 队列迁移、编辑框输入与独立高风险授权弹窗。保留三个 APK 的签名材料，按 [更新步骤](README.md#更新已有设备) 升级。
