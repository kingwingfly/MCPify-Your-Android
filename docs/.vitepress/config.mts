import { defineConfig, type DefaultTheme } from 'vitepress'
import { fileURLToPath } from 'node:url'

const repo = 'https://github.com/kingwingfly/MCPify-Your-Android'
const base = '/MCPify-Your-Android/'
const site = 'https://kingwingfly.github.io' + base
const sections = [
  ['上手', 'Get started', [
    ['overview', '组件与运行方式', 'How Prism works'],
    ['start', '第一次使用', 'Your first task'],
    ['build', '获取安装文件', 'Get the software'],
    ['root', 'Root 安装与更新', 'Root installation and updates'],
    ['shell', '非 root 与 Shizuku', 'Android shell and Shizuku']
  ]],
  ['连接手机', 'Connect', [
    ['gateway', 'Linux 与 SSH', 'Linux and SSH'],
    ['network', 'USB、无线调试与局域网', 'USB, wireless debugging and LAN'],
    ['clients', 'MCP 客户端', 'MCP clients'],
    ['termux', 'Termux、PRoot 与 chroot', 'Termux, PRoot and chroot']
  ]],
  ['日常使用', 'Use Prism', [
    ['manager', 'Manager 设置', 'Manager settings'],
    ['permissions', '权限与审批', 'Permissions and approvals'],
    ['displays', '投屏、气泡与接手', 'Viewer and takeover'],
    ['inbox', '总结通知', 'Summarize notifications'],
    ['delivery', '共用进度', 'Share progress'],
    ['faq', '常见问题', 'Troubleshooting']
  ]]
] as const

function navigation(en: boolean): DefaultTheme.Config {
  const prefix = en ? '/en/' : '/'
  return {
    nav: [
      { text: en ? 'Guide' : '使用指南', link: prefix + 'start' },
      { text: en ? 'Help' : '常见问题', link: prefix + 'faq' },
      { text: en ? 'Developers' : '开发者', items: [
        { text: en ? 'Contribute' : '参与开发', link: repo + '/blob/main/CONTRIBUTING.md' },
        { text: en ? 'MCP reference' : 'MCP 参考', link: repo + '/blob/main/docs/reference/mcp.md' },
        { text: en ? 'Changelog' : '更新记录', link: repo + '/blob/main/CHANGELOG.md' }
      ] }
    ],
    sidebar: sections.map(([zh, english, pages]) => ({
      text: en ? english : zh,
      items: pages.map(([slug, label, translated]) => ({
        text: en ? translated : label, link: prefix + slug
      }))
    })),
    docFooter: { prev: en ? 'Previous' : '上一页', next: en ? 'Next' : '下一页' },
    outline: { label: en ? 'On this page' : '本页内容', level: [2, 3] },
    footer: { message: en ? 'Prism · An Android companion for MCP clients' : 'Prism 棱镜 · 通过 MCP 连接 Android' }
  }
}

export default defineConfig({
  title: 'Prism',
  description: 'Connect Android to MCP clients from Linux or Termux.',
  base,
  srcDir: 'guide',
  rewrites: id => id.replace(/^zh\//, ''),
  vite: { publicDir: fileURLToPath(new URL('../../artwork', import.meta.url)) },
  transformHead({ pageData }) {
    const name = pageData.relativePath.replace(/^zh\//, '').replace(/index\.md$/, '').replace(/\.md$/, '.html')
    return [
      ['link', { rel: 'canonical', href: site + name }],
      ['meta', { property: 'og:url', content: site + name }],
      ['meta', { property: 'og:title', content: pageData.title + ' · Prism' }],
      ['meta', { property: 'og:description', content: pageData.description || 'MCPify Your Android' }],
      ['meta', { property: 'og:image', content: site + 'prism.png' }],
      ['meta', { name: 'twitter:card', content: 'summary_large_image' }]
    ]
  },
  head: [
    ['link', { rel: 'icon', href: base + 'manager.svg' }],
    ['meta', { name: 'theme-color', content: '#006d60' }],
    ['meta', { property: 'og:site_name', content: 'Prism' }],
    ['meta', { property: 'og:type', content: 'website' }]
  ],
  sitemap: { hostname: site },
  locales: {
    root: {
      label: '简体中文', lang: 'zh-CN',
      themeConfig: {
        ...navigation(false), langMenuLabel: '切换语言', returnToTopLabel: '回到顶部',
        sidebarMenuLabel: '目录', darkModeSwitchLabel: '外观', skipToContentLabel: '跳到正文',
        lightModeSwitchTitle: '切换到浅色', darkModeSwitchTitle: '切换到深色'
      }
    },
    en: { label: 'English', lang: 'en', themeConfig: navigation(true) }
  },
  themeConfig: {
    logo: '/manager.svg',
    // Heading IDs are localized. Translate the page without copying a stale anchor.
    i18nRouting: (_data, route, target) => {
      const path = route.data.relativePath.replace(/^(zh|en)\//, '').replace(/index\.md$/, '').replace(/\.md$/, '.html')
      return (target === 'en' ? '/en/' : '/') + path
    },
    socialLinks: [{ icon: 'github', link: repo }],
    search: { provider: 'local', options: {
      locales: { root: { translations: {
        button: { buttonText: '搜索指南', buttonAriaLabel: '搜索指南' },
        modal: {
          displayDetails: '显示详情', resetButtonTitle: '清空搜索', backButtonTitle: '返回',
          noResultsText: '没有找到相关页面', footer: { selectText: '选择', navigateText: '移动', closeText: '关闭' }
        }
      } } },
      miniSearch: { options: {
        tokenize: (text: string) => Array.from(new Intl.Segmenter('zh', { granularity: 'word' }).segment(text))
          .filter(part => part.isWordLike).map(part => part.segment)
      } }
    } }
  }
})
