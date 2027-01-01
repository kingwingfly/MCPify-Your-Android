# 添加 MCP 客户端

[保存路由](gateway.md)后，在 Prism Gateway 选中路由，点「MCP 配置」，选择客户端并复制。也可由持有配置的账号在 **Linux 电脑或 SSH 终端** 执行以下命令，打印 `desk` 路由的 Codex 项目配置。它不会写入项目。跨用户时把 `"$(id -u)"` 换成运行客户端的 UID。

```bash
phone-mcp-proxy gateway --config "$HOME/.config/phone-mcp/gateway.toml" \
  --print-for "$(id -u)" --route desk --client codex
```

## 配置放在哪里

| 客户端 | `--client` | 项目文件或字段 |
| --- | --- | --- |
| Codex | `codex` | `.codex/config.toml` |
| Antigravity CLI | `agy` | `.agents/mcp_config.json` |
| Claude Code | `claude` | `.mcp.json` |
| DeepSeek Harness | `dsh` | `phone.cordis.yml` |
| Gemini CLI | `gemini` | `.gemini/settings.json` |
| Cursor | `cursor` | `.cursor/mcp.json` |
| VS Code | `vscode` | `.vscode/mcp.json` |
| OpenCode 2 | `opencode` | `opencode.jsonc` · `mcp.servers` |
| JSON | `json` | `mcpServers` |

合并到现有文件中，保留已配置的服务器。dsh 用 `dsh web --patch ./phone.cordis.yml` 加载。若要给多个项目使用，先检查每个项目的信任范围。不向项目复制证书、私钥或整个 `proxy.toml`。

## 确认连通

从项目目录启动客户端。核对项目和启动命令后信任。支持 `/mcp` 的客户端可用它查看条目。默认只读的路由只有 `-readonly`，允许操作的路由还有 `-act`。电脑导出的配置只负责连接，工具列表由[手机授权](permissions.md)决定。

## 给不同客户端设置默认任务

在面板里选一个已有的[订阅绑定](delivery.md)。命令行可以追加 `--default-subscription daily`，需要能连到手机。Gateway 会把名称换成稳定 ID，改名后仍能用，删除重建需重新导出。

默认仅预览。要让客户端在成功总结后确认进度，还需在手机允许「领取与确认」，启用操作端点，导出时勾选「总结成功后确认」或加 `--ack-after-summary`。这会向客户端提供操作说明，需客户端实际执行。
