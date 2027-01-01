# 配对与证书命令

首次接入推荐在[面板或终端申请配对](../guide/zh/gateway.md)，由机主在手机核对并批准。本页从源码根目录运行。安装系统包后可以省去 `./target/release/`。

`agent pair-usb` 根据手机上安装的 Manager 自动选择模式。也可显式传入 `--mode root` 或 `--mode shell` 限定版本。提交到取回期间若版本或手机更换，操作会停止。以下 **在手机上执行管理操作** 的 ADB 子命令默认使用 root。非 root 手机请在子命令后加 `--mode shell`，例如 `agent submit --mode shell`、`agent collect --mode shell`。生成本地申请和安装已获批准的凭据不需要这个参数。

## 管理员直接登记

`agent enroll` 使用可信管理 ADB 直接登记身份。此入口与在手机批准的 `agent pair-usb` 不同。交给普通客户端前先在手机核对有效权限和应用范围。

在有管理权限的可信电脑上，由桌面账号登记一次。使用常驻 Gateway 时，登记后回到路由配置，跳过最后一条命令。同账号直接连接单台手机时，才把最后一条命令输出的 `mcpServers` 合并到客户端。

```bash
profile="$HOME/.config/phone-mcp/agents/workstation-a"
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent enroll --name workstation-a
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config
```

已登记的账号直接复用 `$profile/proxy.toml`。如果连接了多台手机，登记时用 `--serial` 选择目标。

在 Gateway 面板通过 ADB 申请配对，或用 `agent pair-usb`、`agent submit` 提交申请时，Manager 会提醒机主核对申请。点通知只会打开待审批列表。请比较手机和电脑上的名称与完整指纹，确认一致后再批准。若关闭了通知，可直接打开「远程访问 → 配对身份 → 待审批」。上面的管理员命令 `agent enroll` 直接登记，不产生待审批申请。

## 新电脑扫码接入

适用于已经初始化手机 CA 且 Manager 已连接的两种版本。请在可信局域网内进行。**确认扫码授权会打开手机的局域网监听。** 想保持关闭时，请用下一节的文件配对。

在新电脑上将 `192.168.1.23` 换成本机局域网 IPv4 地址。电脑会生成两把客户端私钥，并在临时端口等待手机连接。

```bash
profile="$HOME/.config/phone-mcp/agents/office"
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent pair --name office --listen 192.168.1.23:0
```

1. 3 分钟内用可信的本地扫码工具读取终端中的二维码，在手机上选择 Prism Manager。若扫码工具只返回文本，点「远程访问 → 配对身份」右上角的「＋」新建配对，粘贴配对链接。已配对电脑日常连接无需再添加。请勿转发链接或上传截图。终端放不下时可加 `--svg "$profile/invite.svg"`，扫码后删除文件。
2. 在解锁的手机上核对电脑地址、配对身份名称和完整申请指纹，再点批准。手机会向这台电脑送回签发的证书。
3. 在 Manager 的「设置 → 手机服务 → 手机服务证书」下找到指纹，将前 16 个十六进制字符连续输入电脑终端。成功后可运行 `./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config`。此配置直连手机，无需管理 ADB。

扫码批准后只开启选定地址的监听，局域网发现保持关闭。在「设置 → 手机服务」可随时关闭监听。地址变化后可在这里选择新地址，在电脑上[填写备用地址或启用局域网发现](../guide/zh/network.md)。无需重新扫码。

## 另一台电脑通过隧道接入

管理用的 ADB 权限由手机主人保管。远端电脑需要一条由主人提供的专用隧道，把本机回环端口转发到手机的 `127.0.0.1:8765`。以下步骤只交换申请和批准文件，双方通过另一条可信渠道核对命令输出的 SHA-384 摘要。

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

已有管理权限的主人也可直接用 `agent approve` 代替上述提交、手机确认和取回步骤。可运行 root 命令的电脑，以及非 root 部署中拥有完整 Shell 权限的工具，都具有管理能力。

3. 新电脑核对批准文件摘要，替换 `GRANT_DIGEST`，安装证书并导出使用现有隧道的配置。

```bash
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" agent install --grant grant.json --sha384 GRANT_DIGEST
./target/release/phone-mcp-ctl --pki-dir "$profile/pki" print-mcp-config --auto-adb-forward=false
```

## 管理配对身份

打开 **远程访问 → 配对身份**（Remote → Identities）。列表里每行是一份配对，显示它的连接数和绑定数。点开后能分别看到只读连接、操作连接和订阅绑定。「捕获的消息 → 订阅绑定」列出已加入的订阅和进度，点开可加入已有绑定。要新建或复制进度，请到「收件箱 → 订阅」。展开「配对证书」可核对操作证书的指纹、到期时间及续期设置。

**为什么没开客户端也有连接？** 手机统计的是通过认证的连接。投屏和 Gateway 的状态查询也会建立连接，同一个客户端还能同时连接只读和操作端点。顶部「已连接」表示 Manager 连上了手机服务。最近活动只保留到本次服务结束。

在「应用与副屏」[关联应用策略](../guide/zh/permissions.md)。未关联策略或暂停访问时，所有应用都被禁止。受保护的应用和安全窗口仍受全局限制。已有配对首次编辑时会保留原有消息来源限制。解除这项限制可能使之前被挡住的已共享会话恢复可读。

主人可以在这里撤销登记。命令行对应 `./target/release/phone-mcp-ctl agent list` 和 `./target/release/phone-mcp-ctl agent revoke --name workstation-b`。撤销会使该身份的两张证书同时失效。

### 给已配对身份改名

改名会重新签发只读和操作证书。私钥、权限、订阅绑定、进度和副屏归属都保留。原证书立即失效，已有连接需要重连。Gateway 的路由名和 MCP 配置名保持原样。

先退出使用这份身份的客户端，确认没有未完成的续期。以下步骤需要支持改名的控制程序和手机本地管理命令。只在手机主人管理的终端执行签发。

1. 在持有客户端密钥的账号执行 `phone-mcp-ctl --pki-dir "$pki" agent rename-request --name "$new"`。`$pki` 是已有配置的密钥目录。只把生成的公开申请 `rename.pending` 交给机主。
2. 机主在 Manager 核对原身份和当前操作证书的完整指纹，核对新名称及申请全文的 SHA-384。在手机本地管理终端执行 `phone-mcpd authority rename --name "$old" --new-name "$new" --sha384 "$act_pin" --request-sha384 "$request_sha" < rename.pending > grant.json`。用 `sha384sum grant.json` 核对要交给客户端的公开授权。
3. 客户端使用机主提供的完整授权摘要执行 `phone-mcp-ctl --pki-dir "$pki" agent install --rename --grant grant.json --sha384 "$grant_sha"`。完成后可从原项目启动。

如果签发后连接中断，保留 `rename.pending`。先由机主用 `phone-mcpd authority collect --name "$new" --sha384 "$request_sha" > grant.json` 取回已签发的结果，再核对摘要并完成第 3 步。不要重新提交改名。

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

## 数据备份

- `backup-master-key` 只备份加密后的数据库主密钥，恢复事件还需要数据库文件。
