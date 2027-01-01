# 在 Linux 连接手机

Gateway 在电脑上给 MCP 客户端提供服务，持有手机签发的配对凭据。控制面板、投屏窗口和后台服务可以分别开关。单账号、单手机也可以只让客户端按需启动代理。

## 配对一次

在普通账号下运行 `phone-mcp-view --panel`，按[计算器示例](start.md)完成配对并保存路由。已经有 `proxy.toml` 就选择「已有配置」。无桌面时，连接一台已授权的 ADB 手机，向 root Manager 提交申请。

```bash
umask 077
profile="$HOME/.config/phone-mcp/agents/workstation"
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation
```

在 Manager → 远程访问 → 配对身份 → 待处理请求，核对电脑和手机的完整摘要。批准「仅配对」后保持相同 ADB 连接，在原终端取回授权。

```bash
phone-mcp-ctl --pki-dir "$profile/pki" agent pair-usb --name workstation --collect
```

## 创建路由

面板已经保存路由时直接跳到启动步骤。手工配置时，在 `~/.config/phone-mcp/gateway.toml` 添加以下内容，路径相对配置文件。非 root 设备改用[已登记的路径](shell.md)。

```toml
[[route]]
name = "desk"
profile = "agents/workstation/proxy.toml"
access = "act"
transport = "adb"
```

`access = "act"` 提供只读和操作端点。删掉这一行只提供只读端点。默认只允许当前账号。要给另一账号使用，填 `client_uid = 1001`，把数字替换为 `id -u 用户名` 的结果。**同一 UID 的所有进程都能使用这条路由。** 不互信的客户端应分账号、分身份和凭据目录。首次启动会绑定 UID。

## 启动 Gateway

从源码运行时，在持有凭据的账号下前台启动，另开终端[配置客户端](clients.md)。

```bash
cfg="$HOME/.config/phone-mcp/gateway.toml"
chmod 600 "$cfg"
phone-mcp-proxy gateway --config "$cfg" --check
phone-mcp-proxy gateway --config "$cfg"
```

安装了系统包时，也可以让 systemd 随登录启动。先停止同一路由的前台服务，用普通账号执行。配置默认位于 `$XDG_CONFIG_HOME/phone-mcp` 或 `~/.config/phone-mcp`。

```bash
systemctl --user daemon-reload
systemctl --user enable --now phone-mcp-gateway.service
systemctl --user status phone-mcp-gateway.service
```

改路由后执行 `systemctl --user restart phone-mcp-gateway.service`，已有连接会中断。只关面板不会中断。面板里的「暂停」会断开并阻止该 Gateway 重连，重启后仍然暂停。

## SSH 和后台任务

无需 GNOME，审批由手机处理。SSH 断开后，客户端进程及用户服务都需要继续运行。在最后一次注销后也需要用户服务时，可让管理员评估为对应账号开启 systemd linger。它不会替你保存客户端任务。

## 只启动一个代理

也可以把下面的命令作为同一账号 MCP 客户端的启动命令。需要操作时另配 `--endpoint act`。若使用可直连的地址，去掉 `--auto-adb-forward`。选择[手机本机](termux.md)时用本机专用配置。

```bash
phone-mcp-proxy stdio --endpoint readonly --preview silent --auto-adb-forward \
  --config "$HOME/.config/phone-mcp/agents/workstation/proxy.toml"
```
