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

## 两条 Android 启动路径

- **Root** 由 `/data/adb/service.d/90-phone-mcpd.sh` 启动，数据位于 `/data/adb/phone_mcpd`。手机组件使用反向 Unix 套接字，核对对端进程和 APK 签名。
- **Shell** 由 ADB 或 Shizuku 在 UID 2000 下启动，数据位于 `/data/local/tmp/phone_mcpd`。部署时登记 Manager 签名，`shell-pair` 写入独立的组件密钥。连接时检查组件身份，再通过 `PMS1` 建立新会话。详见[安全边界](security.md)。
- 两条路径共用待审批队列和权限裁决。Manager 的通知及页面只提交机主选择。配对和权限变更由服务核对，Display 与 Capture 没有审批接口。

## 副屏尺寸与例外

[Android 适配层](../../crates/phone-mcp-daemon/src/android.rs)读取显示尺寸和密度。读取失败时有 1080 × 2340、440 dpi 的默认值。实际副屏由创建参数和气泡可用区域决定。布局更新后必须依据新的 `layout_id` 重新观察。请区分这些默认值、模拟器的固定测试坐标，以及按应用启用的例外。

[ShellHelper](../../phone-vd-host/src/io/local/vdhost/ShellHelper.java) 仅为 `TOP_INSET_PACKAGES` 中的微信任务保留 1 像素顶部空间，解决重复顶栏。它不平移触点，也不保证文字输入。实验记录见[开发交接](../../HANDOFF.md)。

## 修改前先定位边界

- [身份和连接](../decisions/identity.md)决定请求属于谁。
- [应用策略](../decisions/app-policies.md)决定可以操作哪些应用。
- [安全边界](security.md)说明哪些行为始终拒绝。
- [贡献说明](../../CONTRIBUTING.md)索引构建、测试和发布。
