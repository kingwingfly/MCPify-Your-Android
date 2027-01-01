# Prism 系统结构

从 [MCP 客户端配置](../guide/zh/clients.md)可以找到入口。下图展示 Linux 的常驻模式。

```text
MCP client → stdio connect → Unix socket → Gateway
                                              ↓ mTLS over ADB or LAN
                      Android              phone-mcpd
                                          ↙    ↓     ↘
                                     Manager Capture Display
```

## 跟踪一次请求

1. [proxy](../../crates/phone-mcp-proxy) 负责客户端 stdio、Gateway 路由和重连。桌面面板通过独立的机主 socket 获取有限状态。单机模式可省去多用户路由，Termux 的 `--on-device` 直接连接手机回环。
2. [core](../../crates/phone-mcp-core) 提供证书、请求签名、IPC 定义和安全规则。[daemon](../../crates/phone-mcp-daemon) 在手机端从当前证书解析身份，核对端点、会话和应用权限。审批等待不占用输入锁。
3. [Manager](../../phone-bridge) 通过离线 WebView 管理权限并接收审批。[Display](../../phone-vd-host) 负责手机气泡和画中画。独立的 `shell_helper.dex` 随 daemon 部署，在目标副屏执行操作。Linux [查看器](../../crates/phone-mcp-view) 是可选的独立连接。
4. [Capture](../../phone-capture) 是唯一的通知监听和分享入口。服务决定过滤、存储和是否清除通知。采集与远程共享各自授权。消息处理见[共享进度](../decisions/message-delivery.md)。
5. [ctl](../../crates/phone-mcp-ctl) 处理部署、配对和本地管理。首次安装和日常 MCP 调用持有的权限不同。

## 修改前先定位边界

- [身份和连接](../decisions/identity.md)决定请求属于谁。
- [应用策略](../decisions/app-policies.md)决定可以操作哪些应用。
- [安全边界](security.md)说明哪些行为始终拒绝。
- [贡献说明](../../CONTRIBUTING.md)索引构建、测试和发布。
