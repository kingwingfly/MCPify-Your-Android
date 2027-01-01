# 在 Linux 连接手机

Gateway 在电脑上给 MCP 客户端提供服务，持有手机签发的配对凭据。控制面板、投屏窗口和后台服务可以分别开关。单账号、单手机也可以只让客户端按需启动代理。

## 配对一次

以下命令都在 **Linux 电脑** 上由保存配对凭据的普通账号执行。第一次使用，先让[手机服务](overview.md)运行起来。桌面用户运行 `phone-mcp-view --panel` 打开面板，按[计算器示例](start.md)完成配对并保存路由。已经有 `proxy.toml` 就选择「已有配置」。

**无桌面或通过 SSH 使用**，连接一台已授权的 ADB 手机。下面的命令在本地生成身份密钥，再向手机提交配对申请。`pair-usb` 能从已安装的 Manager 识别 root 和非 root 两种模式。

```bash
# 只允许当前账号访问新文件
umask 077
profile="$HOME/.config/phone-mcp/agents/workstation"
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation
```

在手机 Manager → 远程访问 → 配对身份 → 待审批，核对电脑和手机的完整摘要。批准「仅配对」后保持相同 ADB 连接，在原终端取回授权，生成 `$profile/proxy.toml`。

```bash
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation --collect
```

### 新电脑没有 ADB 授权

手机服务已运行且 Manager 已连接时，也可在可信局域网选择面板的「二维码」配对。用手机上可信的扫码工具打开链接。核对名称、地址和完整申请指纹再批准，随后在电脑输入 Manager 显示的服务证书指纹前 16 位。**批准会开启手机局域网监听**。不要转发二维码或上传截图。首次安装手机服务仍需可信电脑上的 ADB。

## 创建路由

面板已经保存路由时直接跳到启动步骤。手工配置时，在 `~/.config/phone-mcp/gateway.toml` 添加以下内容，路径相对配置文件。若本次用了不同的身份名，请同步修改 `profile`。

```toml
[[route]]
name = "desk"
profile = "agents/workstation/proxy.toml"
access = "act"
transport = "adb"
```

`access = "act"` 提供只读和操作端点。删掉这一行只提供只读端点。默认只允许当前账号。要给另一账号使用，填 `client_uid = 1001`，把数字替换为 `id -u 用户名` 的结果。**同一 UID 的所有进程都能使用这条路由。** 不互信的客户端应分账号、分身份和凭据目录。首次启动会绑定 UID。

## 启动 Gateway

**源码、压缩包或没有 systemd** 的环境可以在前台启动。保留该终端，在另一个能找到相同程序的终端[配置客户端](clients.md)。

```bash
cfg="$HOME/.config/phone-mcp/gateway.toml"
# 限制文件权限，检查配置。检查成功后再启动
chmod 600 "$cfg"
phone-mcp-proxy gateway --config "$cfg" --check
phone-mcp-proxy gateway --config "$cfg"
```

安装了系统包时，也可以让 systemd 随登录启动。先停止同一路由的前台服务，用普通账号执行。配置默认位于 `$XDG_CONFIG_HOME/phone-mcp` 或 `~/.config/phone-mcp`。

```bash
# 重新加载服务定义，设为登录时启动并立即运行，最后查看状态
systemctl --user daemon-reload
systemctl --user enable --now phone-mcp-gateway.service
systemctl --user status phone-mcp-gateway.service
```

改路由后执行 `systemctl --user restart phone-mcp-gateway.service`，已有连接会中断。只关面板不会中断。面板里的「暂停」会断开并阻止该 Gateway 重连，重启后仍然暂停。

## SSH 和后台任务

无需 GNOME，审批由手机处理。SSH 断开后，客户端进程及用户服务都需要继续运行。在最后一次注销后也需要用户服务时，可让管理员评估为对应账号开启 systemd linger。它不会替你保存客户端任务。

## 只启动一个代理

同一 Linux 账号可以让 MCP 客户端直接启动下面的只读代理，跳过常驻 Gateway。启动时由代理建立 ADB 转发。需要操作时另配 `--endpoint act`。若使用可直连的地址，去掉 `--auto-adb-forward`。选择[手机本机](termux.md)时用本机专用配置。

```bash
phone-mcp-proxy stdio --endpoint readonly --preview silent --auto-adb-forward \
  --config "$HOME/.config/phone-mcp/agents/workstation/proxy.toml"
```
