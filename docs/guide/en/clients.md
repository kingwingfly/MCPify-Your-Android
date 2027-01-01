# Add an MCP client

After [saving a route](gateway.md), select it in Prism Gateway, choose **MCP config**, pick a client and copy the output. In a **Linux or SSH terminal**, the profile owner can print the Codex configuration for route `desk` with this command. It leaves project files untouched. For another user replace `"$(id -u)"` with the UID running the client.

```bash
phone-mcp-proxy gateway --config "$HOME/.config/phone-mcp/gateway.toml" \
  --print-for "$(id -u)" --route desk --client codex
```

## Project files

| Client | `--client` | Project file or field |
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

Merge the entries into the existing file and keep your other servers. For dsh run `dsh web --patch ./phone.cordis.yml`. Review each project's trust settings. Keep the private keys, certificates and full `proxy.toml` out of projects.

## Check the connection

Launch the client from the project directory. Check the startup commands before trusting it. Use `/mcp` if your client supports it. Read-only routes have a `-readonly` endpoint. Routes with actions also have `-act`. The exported settings connect your client. [Phone permissions](permissions.md) determine the tools it gets.

## Give each client a default task

Select an existing [binding](delivery.md) in the panel or append `--default-subscription daily` to the command. Gateway needs to reach the phone to resolve the name to a stable ID. Renaming retains that ID. Export again if you delete and recreate the binding.

The default is a preview. To advance progress after a successful summary, allow Claim & acknowledge on the phone, enable Act and select the acknowledgment option when exporting or add `--ack-after-summary`. The client must follow these instructions and make the calls.
