# 维护双语文档和网站

中文 [README](../../README.md) 和 [English README](../../README.en.md) 只保留用途、示例、兼容性和入口。普通用户的完整步骤写在 `docs/guide/zh` 和 `docs/guide/en`。同一个主题用同一文件名，正文互相引用时使用相对路径和 `.md` 后缀。GitHub、网站和手机发布包复用同一批文件。

## 本地验证

准备 Node.js 24、npm、Python 3.11+ 与 Chrome 或 Chromium。若浏览器不在常见位置，请先设置 `CHROME` 为可执行文件的绝对路径。命令在仓库根目录执行。

```bash
npm --prefix docs ci --ignore-scripts
npm --prefix docs run check
npm --prefix docs run build
npm --prefix docs test -- --cover
npm --prefix docs run preview
```

开发时用 `npm --prefix docs run dev`。预览时打开终端给出的地址，保留路径 `/MCPify-Your-Android/`。生产站点可以单独运行 `npm --prefix docs test -- --live` 做只读核对。加上 `--cover` 会在构建目录生成分享预览图 `prism.png`。搜索使用构建时生成的本地索引。插图和应用图标来自 [artwork](../../artwork)。

## 新增章节

1. 同时写中文与英文，给两份 README 或已有章节添加入口。`index.md` 仅定义网站首页元数据。网站把中文路径映射到项目根，英文保留 `/en/`。
2. 在 [VitePress 配置](../.vitepress/config.mts) 的 `sections` 添加目录项，在 [发布脚本](../../scripts/release.py) 的 `GUIDES` 添加同名条目。若文中需要新的本地图片，也加到 `offline_docs()`。这个白名单避免把缓存、构建目录或临时文件装进发布包。
3. [链接检查](../../scripts/check-docs.py) 验证本地链接、章节、双语配对和离线依赖。[浏览器测试](../tests/site.mjs) 检查构建后的导航、翻译链接、窄屏、搜索、主题和架构图加载。两份 README 与中英文概览共用 [connections.svg](../../artwork/connections.svg)，离线发布包也会验证这张图。打包逻辑变更另跑 `python3 scripts/test-release.py`。
4. [主题](../.vitepress/theme/Home.vue) 和工具版本独立于 Rust 工程。当前锁定 VitePress 2 预发布版。升级时保留锁文件，复查 `npm --prefix docs audit` 与浏览器回归。

## 上线

仓库 Settings → Pages 的 Source 选择 GitHub Actions。[文档工作流](../../.github/workflows/docs.yml) 在拉取请求中只构建和测试，主分支的相关更改通过检查后部署 `docs/.vitepress/dist`。发布任务只有 Pages 与身份令牌写权限。软件发布、Android 签名和设备部署另行处理。

站点地址为 [中文](https://kingwingfly.github.io/MCPify-Your-Android/) 和 [English](https://kingwingfly.github.io/MCPify-Your-Android/en/)。未来仓库改名时一并核对 `base`、站点地图、导航、测试和 About 链接。
