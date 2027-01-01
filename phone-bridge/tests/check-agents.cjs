// Works on both the source UI and the final root Manager APK.
const assert = require('node:assert/strict')
const { execFileSync } = require('node:child_process')
const { readFileSync } = require('node:fs')
const vm = require('node:vm')

const html = process.argv[2]
  ? execFileSync('unzip', ['-p', process.argv[2], 'assets/ui.html'], { encoding: 'utf8' })
  : readFileSync('phone-bridge/assets/ui.html', 'utf8')
const part = (from, to) => {
  const start = html.indexOf(from)
  const end = html.indexOf(to, start)
  assert(start >= 0 && end > start)
  return html.slice(start, end)
}
assert(html.includes('id="agentNav"') && html.includes('id="view-agents"'))
const boxes = {}
const getElementById = id => boxes[id] ??= {children:[],childElementCount:0,classList:{toggle(){}}, setAttribute(){}, replaceChildren(){this.innerHTML = ""}}
const pin = 'a1'.repeat(48)
const later = Math.floor(Date.now()/1000) + 3*86400
const data = {
  managed: true, pending: [{name: 'workstation', sha384: pin}],
  server_sha384: 'ef'.repeat(48), server_expires_at: later,
  lan: '192.168.16.1:8765',
  agents: [{name: 'expired', sha384: 'b2'.repeat(48), expires_at: 1,lan_connected:false},
    {name:'active', sha384: 'bb'.repeat(48),online:true,lan_connected:false},
    {name:'lan-peer<img onerror=alert(1)>',sha384:'ab'.repeat(48),online:true,lan_connected:true},
    {name:'idle', sha384: 'bc'.repeat(48),online:false,lan_connected:false}],
}
let confirm, rpc, message
const methods = vm.runInNewContext(
  part('const APP_LABELS =', 'function showToast(') +
  part('let agentGeneration =', 'function renderRules(') +
  '({renderAgents, confirmAgent, loadAgents, operationCard, decideHelp, language(v) { resolvedLang = v; lastMeta.ipc_connected = true }})', {
    durationRequest:'', window:{addEventListener(){}}, document: { addEventListener(){}, documentElement:{dataset:{theme:'light'}}, getElementById, querySelector:getElementById },
    updateHeroCopy(){}, renderVdList(){},
    openConfirm(title, description, callback, fingerprint, approving) { confirm = { title, description, callback, fingerprint, approving } },
    showToast(text) { message = text },
    async callRpc(method, args) {
      rpc = {method, args}
      return method === 'list_agents' ? {ok:true, data} : {ok:false, error:'PHONE_LOCKED'}
    },
  })
async function check() {
  for (const lang of ['en','zh']) {
    methods.language(lang)
    const card = methods.operationCard({name: 'demo', request: '12'.repeat(32), sha384: pin, seconds: 42,
      operation: {kind: 'double_tap', package: 'org.example.test', display_id: 7, x: 123, y: 234, keyword: 'Send'}})
    assert(card.includes(lang === 'zh' ? '双击 (123, 234)' : 'Double tap (123, 234)'))
    const request = '34'.repeat(32)
    const assistance = (kind, extra = {}) => methods.operationCard({name:'<img>', request, sha384:pin,
      seconds:kind === 'help' ? 55 : null,
      operation:{kind,package:'<script>', display_id:7, reason:'manual_input', ...extra}})
    const pending = assistance('help'), held = assistance('assisting')
    assert(pending.includes(lang === 'zh' ? '接手' : 'Take over') && !pending.includes('<img>'))
    assert(held.includes(lang === 'zh' ? '交还副屏' : 'Hand back') && !held.includes('<script>'))
    assert(!held.includes('time-left') && !held.includes('decideOperation('))
    const casting = assistance('help', {viewer_check:'012345'})
    assert(casting.includes(lang === 'zh' ? '私密接手' : 'Take over privately'))
    assert(!casting.includes('012345') && !casting.includes('take_with_viewer'))
    const warning = lang === 'zh' ? '已允许原电脑观看' : 'The approved desktop can watch'
    assert(assistance('assisting', {view_only:true}).includes(warning))
    assert(!held.includes(warning))
    const main = {reason:'main_screen_input',viewer_check:'012345'}
    const mainCard = assistance('help',main)
    assert(mainCard.includes(lang === 'zh' ? '请在主屏输入' : 'Type on the main screen'))
    assert(!mainCard.includes('012345') && !mainCard.includes('<script>'))
    assert.equal(assistance('help',{...main,on_phone:true}),'')
    assert(assistance('assisting',main).includes(lang === 'zh' ? '请从主屏打开' : 'Open the app'))
    const moved = assistance('assisting',{...main,on_phone:true,view_only:true})
    assert(moved.includes(lang === 'zh' ? '回到桌面' : 'go Home') && moved.includes('data-moved="true"'))
    assert(!moved.includes(warning) && !moved.includes('time-left'))
    const button = {closest:()=>({dataset:{request,pin},querySelector:()=>({textContent:'Agent A'})})}
    await methods.decideHelp(button,'take')
    assert.equal(rpc.args.help_action,'take')
    assert(!('allow' in rpc.args))
    methods.decideHelp(button,'return')
    assert(confirm.description.includes('Agent A') && rpc.args.help_action === 'take')
    await confirm.callback()
    assert.equal(rpc.args.help_action,'return')
    assert.equal(rpc.args.request, request)
    methods.decideHelp({closest:()=>({...button.closest(),dataset:{pin,request,moved:'true'}})},'return')
    assert(confirm.description.includes(lang === 'zh' ? '重新打开原应用' : 'reopen the app'))
    await confirm.callback()
    assert.equal(rpc.args.help_action,'return')
    assert(card.includes(lang === 'zh' ? '仅允许这次' : 'Allow once'))
    await methods.loadAgents()
    assert.equal(rpc.method, 'list_agents')
    const box = boxes.agentList
    assert(boxes.enrollmentList.innerHTML.includes('workstation'))
    assert(!box.innerHTML.includes('workstation'))
    assert(box.innerHTML.includes(lang === 'en' ? 'Expired' : '已过期'))
    assert(box.innerHTML.includes(lang === 'en' ? 'Connected' : '已连接'))
    assert(box.innerHTML.includes(lang === 'en' ? 'Idle' : '空闲'))
    assert(boxes.phoneService.innerHTML.includes(lang === 'en' ? 'Expires soon' : '即将到期'))
    assert(!box.innerHTML.includes('<img'))
    assert(box.innerHTML.includes(lang === 'en' ? '>LAN<' : '>局域网<'))
    assert(boxes.phoneService.innerHTML.includes('lan-peer&lt;img') && !boxes.phoneService.innerHTML.includes('<img'))
    assert(!boxes.phoneService.innerHTML.includes('>active<') && !boxes.phoneService.innerHTML.includes('>idle<'))
    assert(boxes.enrollmentList.innerHTML.includes(pin))
    for (const action of ['approve','reject','revoke']) {
      rpc = null
      methods.confirmAgent({name: 'workstation', pin, action})
      assert.equal(rpc, null)
      assert.equal(confirm.fingerprint.replace(/\s/g, ''), pin)
      assert.equal(confirm.fingerprint.split('\n').length, 4)
      assert.equal(confirm.approving, action === 'approve')
      await confirm.callback()
      assert.equal(rpc.method,'decide_agent')
      assert.deepEqual({...rpc.args}, { name:'workstation', sha384:pin, action })
      assert.equal(message, lang === 'en' ? 'Unlock your phone first.' : '请先解锁手机。')
    }
  }
  console.log('Agent list, expiry, escaped fields and fingerprint-bound confirmations passed')
}
check().catch(error => { console.error(error); process.exitCode = 1 })
