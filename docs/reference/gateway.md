# Gateway 配置与故障恢复

先按[连接指南](../guide/zh/gateway.md)配对。下列命令从源码根目录执行，使用安装包时去掉 `./target/release/`。

## 常驻 Gateway

在持有配对凭据的 Linux 账号下启动一个 `phone-mcp-proxy`。Gateway 根据本机账号的 UID 允许客户端接入指定路由，再用这条路由的凭据连接手机。一个客户端可以同时连接多台手机。某台离线时，其他路由仍能使用。使用 USB 连接可保持手机局域网监听关闭。

**手机把权限授给配对身份。** 例如，Codex 和 agy 都可以通过电脑上的 `desk` 路由使用手机登记的 `workstation-a`。手机能识别这份配对，无法凭它区分正在使用的客户端。

| 在哪里设置 | 控制什么 |
| --- | --- |
| 电脑的路由 | 哪个 Linux 账号可以通过 Gateway 使用这份配对，以及提供哪些 MCP 端点 |
| 手机的配对身份 | 只读和操作两张证书共用的副屏范围、应用限制、可读会话和进度确认权限 |
| 手机上的临时批准 | 只在发起请求的连接和会话中有效。投屏控制单独批准 |
| 订阅绑定 | 一份任务的处理进度。多个身份可以共用进度，每个身份各自授权 |

**只想把日报和提醒分开**，可给同一身份建两个绑定。**要隔离权限或单独撤销**，请分别配对并配置独立路由。若客户端互不信任，还需用不同的本机账号运行它们。

使用桌面版时，可在[管理面板](#gpui-管理面板)完成配对、路由配置和导出。以下为命令行步骤。

1. 为各路由分别完成一次[手机登记](identity.md)。保留每个身份的 `proxy.toml` 和 `pki` 目录。跨账号共享使用手机签发的独立身份凭据。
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
- 两种路由都可以配置[备用地址或局域网发现](../guide/zh/network.md)，沿用原配对。两项默认都关闭。

3. 在桌面账号下检查配置，导出指定用户的 MCP 启动命令。这两步不连接手机或修改用户绑定。最后一条用于前台运行，选择[登录自启动](#登录自启动)时跳过它。

```bash
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --check
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --print-for 1001
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml
```

4. 按[客户端配置](#客户端配置)合并第二条命令的输出。客户端只运行同一个程序的 `connect` 命令，使用标准输入输出，不需要 ADB、私钥或读取桌面账号的配置。程序路径须对客户端可执行。首次启动服务会把每个配置目录绑定到指定 UID。改给其他用户使用时请单独登记。

默认无窗口。可在[管理面板](#gpui-管理面板)按路由开启自动投屏，或在相应的 `[[route]]` 下设置 `auto_preview = true`。命令行 `--headless` 和 `--preview` 分别强制全部路由关闭和开启自动投屏，使用这两个参数时面板隐藏开关。关闭投屏不会断开 MCP。操作授权方式由机主在 Manager 里选择。按 Ctrl+C 停止 Gateway 并清理它创建的转发。

已连接的会话会在手机服务重启或网络中断后尝试恢复。若获取工具列表（`tools/list`）时连接中断，Gateway 会在尚未收到回复时自动重试一次。**如果操作请求发出后连接中断，请先检查手机上的结果。** Gateway 不会自动重发结果未知的写入。

只要 Gateway 仍在运行，投屏窗口就能独立尝试恢复画面，即使面板和 MCP 客户端已经关闭。手动更换路由、服务端指纹或证书后需重启 Gateway。重启会关闭它管理的投屏窗口并断开本地 MCP 连接，客户端需要重新接入。

## 同一台手机优先 USB，无线备用

如果常在插线和无线调试之间切换，可以给单条 ADB 路由开启 USB 优先。只接一台已授权的 USB 手机，用持有配对凭据的桌面账号执行下面的命令。把 `desk` 换成路由名。

```bash
phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --prefer-usb desk &&
  systemctl --user restart phone-mcp-gateway.service
```

看到 `Phone verified` 表示已用原配对的只读证书通过 USB 验证手机，并把 `usb_serial` 保存到该路由。前台运行的 Gateway 只需执行第一条命令，再重新启动进程。客户端配置和手机授权保持不变。

- 新建或重连时优先走 USB。拔线后，若同一台手机的无线连接已在 `adb devices -l` 中显示为 `device`，可通过无线 ADB 接替。无线端口变化也能识别。Gateway 不会开启无线调试或自动配对。只使用 ADB 时，手机 daemon 可一直关闭局域网监听。
- 插回 USB 时，已建立的会话可以继续走无线。下一次建立连接时会重新选路。断线时结果未知的操作不会自动重发。
- 要恢复原来的选择方式，在该路由删除 `usb_serial` 后重启 Gateway。已有的 `serial` 和配对文件会保留。

## 免 ADB 的局域网直连

手机和电脑在同一可信局域网时，**可以不插线、不开 Android 无线调试，直接使用已经配对的手机**。如果电脑收不到组播，建议手填备用地址。这样重启 Gateway 后也能连接，无需修改防火墙。

1. 在 root 版 Prism Manager 打开 **设置 → 手机服务 → 局域网连接 → 开启**，选择连接电脑的那个网络上的私有 IPv4 地址。手填地址时可以不勾选「允许局域网发现」。
2. 在 Prism Gateway 选中路由，点 **编辑 / Edit**。在 **手机备用地址 / Fallback address** 填手机的内网 IPv4 或电脑 `/etc/hosts` 里的别名。手机显示 `192.168.1.42:8765` 时只填 `192.168.1.42`，端口沿用配对配置。清空这个字段即可移除备用地址。
3. 点 **检查配置 / Review → 保存配置 / Save route → 重启网关 / Restart Gateway → 确认应用 / Apply now**。使用用户服务时也可以在桌面账号下运行 `systemctl --user restart phone-mcp-gateway.service`。Agent 的 MCP 配置不用改。

**拔线前先验证备用连接。** 选中路由，点 **检查局域网 / Check LAN**。有备用地址时只检查该地址，避免发现到的其他地址掩盖旧配置。只启用发现时才检查发现结果。Gateway 独立验证手机证书和只读身份，结果保留一分钟。检查不会切换当前连接、启动投屏或请求操作权限。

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

**Wi-Fi 断了又连上时**，默认需要在手机上重新开启局域网。希望省掉这一步，可以在开启时选择标有 **Wi-Fi** 的地址，勾选 **在此 Wi-Fi 自动恢复 / Resume on this Wi-Fi**。此选项只在手机能核验已保存、使用密码的个人 Wi-Fi 时可用。你可以单独开启它，保持局域网发现关闭。

离开这个网络会断开原有的直连。回到同一份 Wi-Fi 配置后，手机在解锁状态下才会重新监听。锁着时会显示「等待原 Wi-Fi 或手机解锁」。此时仍可在「手机服务」点 **关闭**，取消这次选择。手机服务重启后也会清除选择，局域网默认关闭。

**不需要直连时可以关闭局域网。** 手机服务里的 `WifiWatch` 用于检测 Wi-Fi，打开设置时短暂检查一次。只有启用自动恢复时，它才持续接收系统网络变化。点「关闭」会取消自动恢复、退出监测进程、结束局域网连接并停止通告。手机本机连接和 ADB 转发继续可用。

**如果手机 IP 变了**，电脑也需要知道新地址。已开启发现时可通过组播或已认证的 ADB 连接获知。电脑收不到组播且没有 ADB 时，请更新本机 `/etc/hosts` 映射或路由里的备用 IP。也可以在路由器上给手机保留固定地址。启用了客户端隔离的 Wi-Fi 可能阻止直连。

## 客户端配置

在 Prism Gateway 选中路由，点 **MCP 配置**，选择客户端后复制。面板一次导出一条路由。需要该用户的全部路由时，在 Gateway 所在账号运行下面的命令，将 `1001` 换成 Agent 进程的 UID，`agy` 换成表中的选项。

```bash
./target/release/phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml \
  --print-for 1001 --client agy
```

要让客户端记住[默认绑定](../guide/zh/delivery.md)，点「默认绑定」旁的下拉按钮，从手机为此配对身份创建的绑定中选择。命令行导出时同时指定路由和绑定名，例如下面的 Codex 配置。

```bash
phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml \
  --print-for 1001 --route desk --client codex --default-subscription daily
```

按名称导出时，Gateway 需要正在运行并且能连接手机。它把名字换成固定的绑定 ID，保存在项目配置里。之后在手机把 `daily` 改成「项目日报」，原来的配置仍然有效。删除后再建同名绑定会得到新的 ID，需要重新选择并导出。

默认只预览新增消息。要让两个客户端分工，请在手机给各自的绑定设置「领取与确认」，在有操作端点的路由上启用 `--ack-after-summary`，再把新配置复制到各自项目并重连。默认绑定只引导客户端选择任务，权限由手机裁决。未设默认绑定的项目无需改动。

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

## 从 SSH 使用 Agent

在上面的例子中，Agent 进程的实际 UID 必须是 1001 才能接入 `desk`。可在启动 Agent 的环境里用 `id -u` 核对。SSH 登录名、项目目录和 MCP 客户端名称都不参与认证。

```text
Agent 进程 ──标准输入输出── phone-mcp-proxy connect
                                   │ 本机 Unix socket
                            桌面账号的 Gateway
                                   │ 双向认证 TLS，经 USB 转发或直连
                            手机上的 phone-mcpd
```

Gateway 创建监听 socket，连接双方都核对内核提供的 UID。手机按该路由的证书检查应用权限和副屏归属。只需由 Gateway 持有路由凭据和 USB 调试权限。若客户端账号也能直接使用已授权的 ADB，它还拥有一条独立的调试通道。需要账号隔离时，请同时隔离 ADB 服务和设备权限。

**SSH 断开后继续运行**需要 Gateway 和任务进程都留在后台。先按[登录自启动](#登录自启动)启用服务。如需在最后一次注销后仍运行，管理员可以执行 `sudo loginctl enable-linger GATEWAY_USER`。这会让该账号的 systemd 用户管理器随系统启动，并在注销后继续运行，影响它管理的全部用户服务。用 `loginctl show-user GATEWAY_USER -p Linger` 检查，用 `sudo loginctl disable-linger GATEWAY_USER` 撤销。

在持有 Zellij 会话的账号下新建会话，可使用 `systemd-run --user --scope zellij attach -c phone-work`。在会话里按原来的方式启动 Agent，提交任务后 detach。再次登录时用 `zellij attach phone-work` 返回。`--user` 选择当前用户的服务管理器，切换账号需另行处理。若 Zellij 或 Agent 由另一个账号的用户管理器托管，需另行检查那个账号的生命周期。机器重启不会恢复原进程，手机、USB 转发或隧道也必须保持可用。

## GPUI 管理面板

在运行 Gateway 的桌面账号下打开应用菜单中的 <img src="../../packaging/linux/io.local.phonemcp.Gateway.svg" width="24" align="center" alt=""> **Prism Gateway**，或运行 `phone-mcp-view --panel`。自定义配置时加上与服务相同的 `--config /path/to/gateway.toml`。面板按需打开，关闭它不影响服务或已连接的客户端。只需要 MCP 时可一直使用无窗口版。

**第一次接入**可以先开面板，无需事先创建配置或启动 Gateway。点「添加设备」，选择一种接入方式。

| 接入方式 | 步骤 |
| --- | --- |
| ADB 配对 | 选中已接入 USB 或无线调试的手机，填写新的配对身份名称并提交。核对面板和 root 版 Manager 里的名称与完整申请指纹，在手机批准。面板会自动取回授权，无需开启手机的局域网服务 |
| 二维码 | 输入电脑的局域网 IPv4 地址，使用 root Manager 扫码，核对地址、名称和摘要后批准。在电脑输入手机显示的服务端指纹前 16 位。二维码有效期 3 分钟，请勿转发 |
| 已有配置 | 填写已有身份的 `proxy.toml` 路径，适用于已经配对的设备或经 CLI 登记的非 root 设备 |

**选择设备时**，面板只列出本机 ADB 已知的设备。首次只有一条可用连接时会预选，多条可用时请按型号和连接方式选择。同一手机同时接入 USB 和无线调试会占两行。设备未授权时，先在手机确认调试授权，再刷新列表。原来选中的设备消失后需要重新选择。

**等待批准时**，面板最多检查两分钟，只查询本次申请。点「停止检查」或关闭面板会停止检查，手机上的申请仍由机主处理。若已批准，重新打开「添加设备 → ADB 配对」，选原设备，填入原身份名称，点「取回已有授权」。取回时需保持同一 ADB 连接标识。切换 USB 和无线调试，或无线端口变更后，先恢复原连接。

**配对后**，在 Manager 中给这个身份关联应用策略或加入消费组。仅配对时工具列表为空。

1. 在面板确认路由名和运行 MCP 客户端的 Linux 账号 UID。这个账号下的所有进程都能使用该路由。默认只读，需要操作时选「只读和操作」。备用地址、局域网发现和自动续期按需展开设置。
2. 点「检查配置 → 保存配置」。默认的 systemd 用户服务可以从保存页启动或重启，点「确认应用」才会执行。自定义配置或前台服务请手动重启。重启会断开现有会话。第一次安装还需按[登录自启动](#登录自启动)启用服务。
3. 点 **MCP 配置**，选客户端，按[客户端配置](#客户端配置)复制到对应项目。导出内容包含连接命令、路由和选定的偏好，凭据留在网关账号下。

之后可随时选中路由重新导出 **MCP 配置**，或点 **编辑** 更名、切换传输方式或移除路由。移除路由不会撤销手机上的身份，原有的 UID 绑定也会保留。如需让该身份失效，请在手机撤销相应的配对身份。

**运行中**可以随时打开面板查看或管理连接。

- 左侧列出本机路由，顶部显示持有凭据的网关账号。选中路由可查看手机型号、手机签发的配对身份、获准接入的客户端账号，以及该路由的 MCP 连接数。缺少型号或身份信息时显示「—」。面板通过独立只读会话获取状态，点「刷新」可立即检查连接。
- **只读、操作、投屏**分别显示当前使用的路径。比如先用局域网打开投屏，插回 USB 后再启动 Codex，投屏可以继续走局域网，新连接走 USB。同一类连接走不同路径时会显示「多种连接」。
- **新连接顺序**说明下次连接优先尝试哪条路径。**最近探测**只显示面板上次检查手机走的路径。无线 ADB 依赖 Android 无线调试。局域网直连使用 [Prism 的局域网服务](../guide/zh/network.md)，无线调试可以保持关闭。
- **离线时**，若显示「ADB 转发不可用」，检查手机上的调试授权。若显示「未能建立 MCP 会话」，先在 Manager 核对原配对身份和服务状态。身份仍有效时，可以先刷新，无需重复配对。
- 面板汇总共享会话数、确认进度权限、应用范围和副屏权限。「按应用可用」列出至少在一个应用中开放的动作。单个应用的具体规则请在 Manager 核对。面板不列出权限清单里的应用名、会话名或消息。手机未报告的权限显示「未知」。
- **当前操作**显示最近发起且尚未结束的 MCP 调用、耗时和并发数。手机报告有待审批请求时，面板提示「等待手机确认」。状态按路由刷新。同一身份的多个客户端可能同时工作，短暂调用也可能在两次刷新之间完成。
- 展开 **绑定**，即使没有客户端连接，也可以查看当前身份可读的绑定、待处理数、上次确认时间，以及是否暂停或有历史缺口。点「刷新绑定」更新列表。查看列表不会确认进度。
- 展开 **客户端** 查看每条连接。Codex 同时接入只读和操作端时会有两行。投屏单独列出，标明是否有画面和当前控制模式。切换到控制模式后，实际操作仍要经过手机授权。客户端名称由客户端报告，无法识别时显示「其他客户端」。
- **建连**从开始 TCP 连接计时到 TLS 认证完成，只统计这次成功的连接。它不反映点按延迟或视频延迟。断开时会清空路径和耗时。恢复后保留本条连接最近一次中断的原因，关闭该客户端后清除。
- 使用手机确认时，操作端还会显示临时授权剩余时间或「至断开」。同一连接有多份授权时显示最晚到期的一份。其他应用或绑定仍可能要求确认。只有手机确认该连接在等待审批时，才会标出等待。只读端和无法取得时长的连接显示「—」。连接恢复后若显示「在线 · 无授权」，说明已重新连到手机，下一次受保护操作还需确认。同一路由上的客户端共用配对身份，各条连接单独审批。
- **断开**只结束当前客户端连接，客户端可重新连接。**暂停接入**同时拒绝后续连接，重启后仍生效。**暂停全部接入**作用于这一个 Gateway 的全部路由。恢复后按需重新连接客户端。其他电脑、手机上已经执行的操作和副屏均不受影响。
- **自动投屏**位于「虚拟副屏」标题旁，默认关闭。打开后，该路由的 Agent 在副屏上启动应用时，桌面会自动打开一个投屏窗口。面板把选择保存到 `gateway.toml`，当前连接立即生效。关闭开关只影响之后的自动弹窗。手动关掉窗口后，同一批副屏不会反复弹出。
- 操作路由有副屏时点「打开投屏」可查看和手动操作。需要独占本机控制时先暂停该路由。即使服务以 `--headless` 启动，桌面用户也可以手动打开投屏。
- 点投屏窗口最右侧的 **×** 或面板的 **关闭投屏（Close viewer）**，只会关掉本机投屏窗口，无需手机审批。手机副屏、气泡和 Agent 任务继续运行。想再看时点「打开投屏」。
- 在 GNOME 上，点投屏窗口右上角的图钉，再选系统菜单里的 **置顶（Always on Top）**。菜单里的勾表示已置顶，再选一次即可取消。窗口最大化时先还原。置顶只影响当前电脑窗口，手机接手期间也能用。
- 面板只接受运行 Gateway 的账号管理。最近活动只在内存中保留时间和事件类型，不保存输入文字、画面或 MCP 参数。手机上的全局管理、授权和撤销仍在 Prism Manager。

## 登录自启动

在已安装 Gateway 并配置好路由的 Linux 账号下运行。用户服务默认读取 `XDG_CONFIG_HOME` 下的 `phone-mcp/gateway.toml`，通常是 `~/.config/phone-mcp/gateway.toml`。若手动启动过同一路由，请先用 Ctrl+C 停止。以下命令不加 `sudo`。

```bash
phone-mcp-proxy gateway --config "${XDG_CONFIG_HOME:-$HOME/.config}/phone-mcp/gateway.toml" --check
systemctl --user daemon-reload
systemctl --user enable --now phone-mcp-gateway.service
systemctl --user status phone-mcp-gateway.service
```

服务随 systemd 用户管理器启动，默认无窗口。仅登录 SSH 即可使用。

手动编辑配置文件后执行 `systemctl --user restart phone-mcp-gateway.service`。要停用并取消自启动，执行 `systemctl --user disable --now phone-mcp-gateway.service`。若从源码构建版迁移，记得用安装后的 `phone-mcp-proxy gateway --config ~/.config/phone-mcp/gateway.toml --print-for 1001` 重新生成客户端配置，替换示例 UID。

## 本机 HTTP

- 本机 HTTP 接入使用 `phone-mcp-proxy serve --help`。仅允许回环监听，`--token-file` 需要当前用户私有的令牌文件，内容为 32 个随机字节编码成的 64 个十六进制字符。每次请求带 Bearer 令牌并使用实际监听地址和端口，携带 `Origin` 的请求会被拒绝。
