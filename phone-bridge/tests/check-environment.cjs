// Run with no argument for the source UI, or pass the path to a built Manager APK.
const assert = require('node:assert/strict')
const { execFileSync } = require('node:child_process')
const { readFileSync } = require('node:fs')
const vm = require('node:vm')

const html = process.argv[2]
  ? execFileSync('unzip', ['-p', process.argv[2], 'assets/ui.html'], { encoding: 'utf8' })
  : readFileSync('phone-bridge/assets/ui.html', 'utf8')
function section(from, to) {
  const start = html.indexOf(from)
  const end = html.indexOf(to, start)
  assert(start >= 0 && end > start)
  return html.slice(start, end)
}

const elements = {}
const document = {
  documentElement: { dataset: { theme: 'dark' } },
  getElementById(id) {
    return elements[id] ??= { classList: { add() {}, remove() {} } }
  },
}
const render = vm.runInNewContext(
  section('const APP_LABELS =', 'function showToast(') +
  section('function localText(', 'function approvalLabel(') +
  section('function permissionStatus(', 'function renderVdList(') +
  `(lang, ui, meta, status) => {
    systemLang = lang
    resolvedLang = ui
    renderSelfCheck(meta, status)
    return document.getElementById('selfCheckList').innerHTML
  }`, { document })

for (const lang of ['en', 'zh']) {
  for (const ui of ['en', 'zh']) {
    const meta = { ipc_connected: true, battery_opt_ignored: false, listener_granted: false }
    const status = { capture_connected: true, listener_connected: true, vdhost_connected: true,
      capture_battery_exempt: true, queued_shares: 0 }
    const ok = render(lang, ui, meta, status)
    assert.ok(ok.includes(lang === 'en' ? 'Prism Capture' : '棱镜采集'))
    assert.ok(ok.includes(ui === 'en' ? 'Exempt from battery optimization' : '已忽略电池优化'))
    assert.equal(elements.selfCheckBadge.textContent, '4/4')
    assert.ok(!ok.includes('openBatterySettings()'))

    // A stale positive from Manager must never override Capture's negative.
    meta.battery_opt_ignored = true
    const restricted = { ...status, capture_battery_exempt: false }
    assert.ok(render(lang, ui, meta, restricted).includes('openBatterySettings()'))
    assert.equal(elements.selfCheckBadge.textContent, '3/4')
    assert.ok(render(lang, ui, meta, { ...status, listener_connected: false }).includes('openListenerSettings()'))
    assert.equal(render(lang, ui, { ...meta, ipc_connected: false }, restricted), '')
    assert.equal(elements.selfCheckBadge.textContent, '')
    assert.equal(elements.pendingText.textContent, ui === 'en' ? 'Connecting to service…' : '正在连接手机服务…')
    assert.equal(render(lang, ui, meta, null), '')
    assert.equal(elements.pendingText.textContent, ui === 'en' ? 'Checking…' : '正在检查…')
    for (const unavailable of [
      { ...status, capture_connected: false },
      { ...restricted, queued_shares: null, listener_connected: false },
      { ...status, capture_battery_exempt: undefined },
      { ...status, capture_battery_exempt: 'false' },
    ]) {
      const waiting = render(lang, ui, meta, unavailable)
      assert.ok(waiting.includes(ui === 'en' ? 'Waiting for battery status' : '等待采集组件上报电池状态'))
      assert.ok(!waiting.includes('openBatterySettings()'))
      assert.ok(!waiting.includes('danger') && !waiting.includes('openListenerSettings()'))
      assert.equal(elements.selfCheckBadge.textContent, elements.pendingText.textContent)
    }
    render(lang, ui, meta, status)
    assert.equal(elements.selfCheckBadge.textContent, '4/4')
  }
}
console.log('Environment checks passed')
