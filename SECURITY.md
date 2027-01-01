# Security reports · 安全报告

## 私下报告

请先查看仓库的 [Security 页面](https://github.com/kingwingfly/MCPify-Your-Android/security)。如果页面提供 **Report a vulnerability**，请在那里私下报告。若没有，先通过你已知的维护者私密渠道联系。没有私密渠道时，可在公开 Issue 中只请求维护者提供联系方式，等建立私密渠道后再描述细节。

说明受影响的版本、Android 模式、连接方式、预期和实际结果。请只用模拟数据复现。不要公开复现细节、未修复漏洞、设备标识、真实通知、截图、密钥、二维码、配对申请或完整日志。

若怀疑身份凭据泄露，先在手机撤销该身份并检查其他会话。按需关闭局域网，在受信任的环境中重新配对。关闭查看器或移除电脑路由不会撤销手机授权。

## Private reporting

Check the repository’s [Security page](https://github.com/kingwingfly/MCPify-Your-Android/security) for **Report a vulnerability**. If unavailable, contact a maintainer privately through a channel you already know. If you have no private channel, open an issue asking only for a private contact. Wait for a confidential channel before sharing details.

Include the affected version, Android mode, connection type, expected behavior and observed result. Use synthetic data. Keep reproductions, unpatched vulnerabilities, device identifiers, personal messages, screenshots, keys, QR codes, pairing requests and full logs out of public issues.

If a credential may have leaked, revoke the identity on the phone and check other sessions. Turn off LAN access if needed and pair again in a trusted environment. Closing a viewer or removing a desktop route leaves phone grants intact.

See [security boundaries](docs/development/security.md) for design details.
