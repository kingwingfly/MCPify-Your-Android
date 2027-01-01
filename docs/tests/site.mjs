import assert from 'node:assert/strict'
import { existsSync, readdirSync } from 'node:fs'
import { chromium } from 'playwright-core'
import { preview } from 'vite'

const base = '/MCPify-Your-Android/'
const remote = process.argv.includes('--live')
const server = remote ? null : await preview({
  configFile: false, base, appType: 'mpa',
  build: { outDir: '.vitepress/dist' },
  preview: { host: '127.0.0.1', port: 0 }
})
const origin = remote ? 'https://kingwingfly.github.io' : 'http://127.0.0.1:' + server.httpServer.address().port
const chrome = process.env.CHROME || ['/usr/bin/google-chrome-stable', '/usr/bin/google-chrome', '/usr/bin/chromium'].find(existsSync)
const browser = await chromium.launch({ executablePath: chrome })
const errors = new Set()

// Render the English cover from the real homepage at GitHub's 2:1 preview size.
async function renderCover(page) {
  await page.setViewportSize({ width: 1280, height: 640 })
  await page.goto(origin + base + 'en/', { waitUntil: 'networkidle' })
  await page.locator('.intro').screenshot({
    path: '.vitepress/dist/prism.png',
    style: `
      .intro { width: 1280px; height: 640px; padding: 60px 64px; margin-left: -64px; background: linear-gradient(125deg, white 15%, #eaf8f5) }
      .VPNav, .intro .actions, .scene i { visibility: hidden }
      .intro .pitch { transform: translateY(38px) }
      .intro .kicker { font-size: 24px }
    `
  })
}

try {
  const page = await browser.newPage({ reducedMotion: 'reduce', colorScheme: 'light' })
  page.setDefaultTimeout(10000)
  page.on('pageerror', error => errors.add(error.message))
  page.on('console', msg => { if (['error', 'warning'].includes(msg.type())) errors.add(msg.text()) })
  page.on('response', res => { if (res.status() >= 400) errors.add(res.status() + ' ' + res.url()) })
  page.on('request', req => {
    if (req.url().startsWith('http') && !req.url().startsWith(origin + base)) errors.add('Unexpected request ' + req.url())
  })
  const pages = readdirSync('guide/zh').filter(name => name.endsWith('.md')).map(name =>
    name === 'index.md' ? '' : name.replace('.md', '.html'))
  for (const lang of ['', 'en/']) {
    const root = origin + base + lang
    const other = origin + base + (lang ? '' : 'en/')
    const names = new Set(pages.map(name => root + name))
    for (const name of pages) {
      if (remote && !['', 'overview.html', 'start.html', 'build.html', 'shell.html', 'termux.html', 'delivery.html'].includes(name)) continue
      await page.setViewportSize({ width: 1366, height: 900 })
      const response = await page.goto(root + name, { waitUntil: 'load' })
      assert.equal(response.status(), 200, name)
      await page.locator('.VPNavBarSearchButton').waitFor()
      const expected = lang ? 'en' : 'zh-CN'
      assert.equal(await page.locator('html').getAttribute('lang'), expected, name)
      assert.equal(await page.locator('h1').count(), 1, name)
      if (name === 'overview.html') {
        const diagram = page.locator('.vp-doc img').first()
        await diagram.scrollIntoViewIfNeeded()
        await diagram.evaluate(img => img.decode())
        assert(await diagram.evaluate(img => img.naturalWidth > 0 && img.alt.length > 0),
          'missing connection diagram or accessible description')
      }
      const alternate = page.locator('header a[lang]').first()
      assert.equal(await alternate.evaluate(link => link.href), other + name, 'translation of ' + name)
      const links = await page.locator('a:not([lang])').evaluateAll(nodes => nodes.map(node => node.href.split('#')[0]))
      for (const link of links.filter(link => link.startsWith(origin))) {
        assert(names.has(link), 'unexpected local link ' + name + ' → ' + link)
      }
      if (name === 'start.html') {
        for (const url of names) assert(links.includes(url), 'missing navigation link ' + url)
      }
      for (const width of [1366, 768, 390, 320]) {
        await page.setViewportSize({ width, height: 800 })
        const excess = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
        assert.equal(excess, 0, root + name + ' overflows at ' + width)
      }
    }
    await page.setViewportSize({ width: 1280, height: 800 })
    await page.goto(root, { waitUntil: 'networkidle' })
    assert.equal(await page.locator('.paths a[href$="/overview.html"]').evaluate(link => link.href),
      root + 'overview.html')
    await page.locator('a.try').click()
    await page.waitForURL(root + 'start.html')
    const dark = () => page.locator('html').evaluate(el => el.classList.contains('dark'))
    const before = await dark()
    await page.locator('.VPSwitchAppearance:visible').first().click()
    await page.waitForFunction(prev => document.documentElement.classList.contains('dark') !== prev, before)
    await page.locator('.VPNavBarSearchButton').click()
    await page.locator('input[type=search]').fill(lang ? 'Termux' : '副屏')
    const match = page.locator('a.result[href*="' + (lang ? 'termux' : 'displays') + '.html"]').first()
    await match.click()
    assert(page.url().startsWith(root + (lang ? 'termux' : 'displays') + '.html'), 'unexpected search target')
    await page.setViewportSize({ width: 390, height: 840 })
    await page.locator('.VPNavBarHamburger').click()
    await page.locator('.VPNavScreenTranslations button').click()
    await page.locator('.VPNavScreenTranslations a[lang]').click()
    await page.waitForURL(other + (lang ? 'termux' : 'displays') + '.html')
    console.log('Passed', root, 'navigation, responsive layout, theme, search and mobile translation')
  }
  if (process.argv.includes('--cover') && !remote) await renderCover(page)
  assert.deepEqual([...errors], [])
} finally {
  await browser.close()
  await server?.close()
}
