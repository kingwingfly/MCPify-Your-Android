# 常见问题

## MCP 显示 0 个工具或 not started

先看 [Gateway](gateway.md) 中的路由、Linux 用户和端点，再看 Manager 中同一身份的[有效权限](permissions.md)。「仅配对」可能没有工具。只开消息权限时不会出现点按。确认客户端信任当前项目并加载了配置。部分客户端按需启动，试着列出工具。更新权限后重新连接，若 Codex 仍显示旧工具，开一个新会话。

## 已经 Automatic，为什么还要确认

没有控件树的页面会检查「未识别点按」。发送、提交、长按、双击和投屏控制也有额外条件。在手机待审批里核对原因和落点。授权绑定到连接，断线后需要重新确认。

## 收不到审批通知

两种模式都由 Manager 发审批通知。先在总览确认已连接，再检查 Manager 的发通知权限、系统锁屏通知设置和后台运行限制。解锁后进「远程访问 → 配对身份 → 待审批」查看有效请求。超时先检查当前状态，尤其是发送等操作，避免重复执行。

## 非 root 手机重启后连不上

先检查 Shizuku 是否已用无线调试或 ADB 启动，再从 Manager 启动手机服务。在 **Linux 电脑** 执行 `phone-mcp-ctl status --mode shell`，区分服务没启动、Manager 未登记签名和个别组件未配对。按[非 root 恢复步骤](shell.md)修复对应项，保留已有密钥和配对。

## 系统没有气泡开关

先看 Manager → 远程访问 → 副屏是否有活动任务。若任务仍在，可用 MCP 或 [Linux 投屏](displays.md)查看。气泡属于 Prism Display。Manager 的审批通知和 Capture 的通知读取各有单独设置。

## 微信有画面，点输入框却不行

部分应用没有向副屏公开可验证的编辑框。遇到 `NO_FOCUSED_EDITOR` 或 `SCREEN_TREE_UNAVAILABLE` 时，坐标命中也无法证明可以输入。请用[机主接手](displays.md)完成主屏输入，检查内容后交还。

## Agent 总结过了，为什么还有未读

机主未读、绑定待处理是两个计数。普通读取都不改变。要让下一个 Agent 接着工作，请[加入同一绑定并领取、确认](delivery.md)。没有记录时，先核实手机收到通知、规则命中、绑定起点和成员可读范围。

## 拔线后离线，是否必须开无线调试

ADB 路由需要 USB 或无线调试。已配对且服务独立运行的手机可在可信 Wi-Fi [开启直连](network.md)，先在面板点「检查局域网」。手机服务重启后局域网默认关闭。手机上的 [Termux](termux.md) 只用回环地址。

## 如何反馈

到 [GitHub Issues](https://github.com/kingwingfly/MCPify-Your-Android/issues) 提供版本、设备类型、root 状态、连接方式、最小复现步骤和错误码。请用模拟数据，移除会话名、屏幕内容、配对文件和设备标识。安全问题请先看[私下报告说明](https://github.com/kingwingfly/MCPify-Your-Android/blob/main/SECURITY.md)。
