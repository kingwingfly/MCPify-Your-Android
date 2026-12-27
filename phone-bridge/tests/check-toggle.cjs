// Run from the project root. The mock applies the same field updates as SetKillSwitch.
const { readFileSync } = require('node:fs')
const vm = require('node:vm')
const assert = require('node:assert/strict')
const source = readFileSync('phone-bridge/assets/ui.html', 'utf8')
const start = source.indexOf('async function toggleKill(')
const end = source.indexOf('async function openDesktopPreview(', start)
assert(start > 0 && end > start, 'Update the function boundaries if ui.html changed')

const state = {
  capture_paused: false,
  act_paused: true,
  allow_lockscreen_vd: false,
  vd_bubble_enabled: true,
}
const noop = () => {}
const ctx = {
  currentKill: { ...state, act_paused: false },
  renderKillSwitches: noop,
  updateHeroCopy: noop,
  showToast: noop,
  tr: noop,
  refreshAll: noop,
  async callRpc(method, fields) {
    assert.equal(method, 'set_kill_switch')
    Object.assign(state, fields)
    return { ok: true, data: { ...state } }
  },
}
const toggle = vm.runInNewContext(source.slice(start, end) + "\ntoggleKill", ctx)
toggle('capture').then(() => {
  assert.equal(state.capture_paused, true)
  assert.equal(state.act_paused, true, 'changing capture should keep the latest remote pause')
}).catch(error => {
  console.error(error)
  process.exitCode = 1
})
