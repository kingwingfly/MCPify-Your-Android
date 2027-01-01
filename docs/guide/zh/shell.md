# 非 root 与 Shizuku

已在 Android 16 模拟器验证。ARM64 非 root 真机还需完整验证。服务以 Android shell 运行，ADB 与 Shizuku 共用这份权限，只授权给可信设备和应用。电脑负责管理配对和应用范围，普通操作按范围执行，敏感操作需要 MCP 客户端明确确认。客户端不支持或未同意时拒绝。这里没有 root Manager 的手机审批和局域网开关。

## 部署与限制范围

[准备文件](build.md)，只连一台新手机。在第一行确认得到 `2000` 后再继续。已有服务请跳过初始化，已有配对复用原配置。若检测到 root 版，先停下。两种版本不能共存，强制切换不迁移数据。

```bash
adb shell id -u
profile="$HOME/.config/phone-mcp/agents/shell-office"
phone-mcp-ctl deploy --repo-dir . --mode shell
phone-mcp-ctl agent init --mode shell
phone-mcp-ctl --pki-dir "$profile/pki" agent enroll --mode shell --name shell-office
```

先把权限限制在测试应用。下例需要手机使用这个计算器包名，请按实际包名替换。`--package` 可重复，`--no-apps` 禁止全部应用。更新策略会重设续期许可，需保留时显式加 `--auto-renew`。

```bash
pin=$(openssl x509 -in "$profile/pki/client-act-cert.pem" -outform DER | sha384sum | cut -d' ' -f1)
phone-mcp-ctl agent policy --mode shell --name shell-office --sha384 "$pin" --package com.android.calculator2
```

## 配对手机组件

解锁手机，在 Manager 的「设置 → 管理端配对」复制配对码，立即在电脑运行 `phone-mcp-ctl shell-pair`。无需把配对码粘到终端。若提示未清空剪贴板，请手动清除。重装单个组件后只重配相应的 `--peer bridge`、`--peer capture` 或 `--peer vdhost`。重配管理端先复制新码。

## 启动

用 ADB 或无线调试启动 shell 身份的 Shizuku。在 Manager → 设置 → Shizuku 授权，然后启动手机服务。每次手机重启后需重新启动两者。也可在另一个终端前台运行，保持连接。

```bash
adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode shell serve
```

用 `phone-mcp-ctl status --mode shell` 核对服务和三个组件。打开 Gateway 的「添加设备 → 已有配置」，选 `$profile/proxy.toml`。也可以[手填路由](gateway.md)。使用 ADB 转发时保持调试连接。
