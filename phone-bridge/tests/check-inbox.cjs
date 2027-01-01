// Exercise the shipped document in a local browser with synthetic records only.
// CHROME may point to any installed Chromium-compatible executable.
const assert = require('node:assert/strict')
const {execFileSync} = require('node:child_process')
const {readFileSync, mkdtempSync, writeFileSync, rmSync} = require('node:fs')
const {tmpdir} = require('node:os')
const {join} = require('node:path')
const {pathToFileURL} = require('node:url')

const html = process.argv[2]
  ? execFileSync('unzip', ['-p', process.argv[2], 'assets/ui.html'], {encoding:'utf8'})
  : readFileSync('phone-bridge/assets/ui.html', 'utf8')

async function exercise(width, theme) {
  function check(ok, name) {
    if (!ok) throw new Error(name)
  }
  check(innerWidth === width, 'expected mobile viewport width ' + width)
  check(window.initialBackground === (theme === 'dark' ? 'rgb(14, 20, 34)' : 'rgb(246, 249, 255)'),
    'initial canvas matches native background before bridge metadata')
  const $ = selector => document.querySelector(selector)
  const all = selector => document.querySelectorAll(selector)
  const scrollLocked = () => getComputedStyle(document.documentElement).overflowY === 'hidden'
  async function finishDismissal(id) {
    const motions = $(id+' .sheet').getAnimations()
    motions.forEach(a=>a.finish())
    await Promise.allSettled(motions.map(a=>a.finished))
  }
  function trackHeader(selector) {
    const header = $(selector)
    const top = header.getBoundingClientRect().top
    const y = scrollY
    check(header.offsetHeight > 0, selector + ' is visible')
    return (label) => {
      check(header.getBoundingClientRect().top === top && scrollY === y,
        selector + ' stays in place ' + label)
    }
  }
  const touch = (el, type, x, y, time) => {
    const point = new Touch({identifier:1, target:el, clientX:x, clientY:y})
    const event = new TouchEvent(type, {
      bubbles:true, cancelable:true, touches:['touchend','touchcancel'].includes(type) ? [] : [point], changedTouches:[point]
    })
    Object.defineProperty(event, 'timeStamp', {value:time})
    return el.dispatchEvent(event)
  }
  const drag = (el, dx, dy = 0, x = 170, end = 'touchend', duration = 250) => {
    touch(el, 'touchstart', x, 300, 0)
    touch(el, 'touchmove', x + dx, 300 + dy, duration)
    touch(el, end, x + dx, 300 + dy, duration + 5)
  }
  function checkCover(row, side = '') {
    // Complete the cover and the delayed hide in virtual time, including on cancel.
    row.getBoundingClientRect()
    row.getAnimations({subtree:true}).forEach(animation => animation.finish())
    const cover = row.querySelector('.conv-row').getBoundingClientRect()
    const outer = row.getBoundingClientRect()
    check(cover.top === outer.top && cover.bottom === outer.bottom, 'full height cover')
    if (!side) check(cover.left === outer.left && cover.right === outer.right, 'full width cover')
    for (const action of row.querySelectorAll('.conv-action')) {
      const exposed = !!side && action.classList.contains(side)
      const css = getComputedStyle(action)
      check(css.opacity === (exposed ? '1' : '0'), 'only the exposed action may be painted')
      check((css.pointerEvents !== 'none') === exposed, 'covered actions ignore taps')
      if (exposed) {
        const rect = action.getBoundingClientRect()
        check(side === 'pin' ? rect.right === cover.left : rect.left === cover.right, 'action aligns with cover')
      }
    }
  }
  const event = (id, title = 'Tea Club') => ({
    id, title, source:'notification', package:'example.chat', text:'Full message ' + id,
    captured_at_ms:1700000000000 + id * 1000
  })
  const keys = ['a'.repeat(32), 'b'.repeat(32)]
  const chats = [
    {thread_id:keys[0], latest:event(128), count:126, unread:2},
    {thread_id:keys[1], latest:event(2, '<img src=x>'), count:1, unread:1}
  ]
  const history = Array.from({length:126}, (_, i) => event(128 - i))
  const meta = {ipc_connected:true, local_uds:false, system_lang:'en', system_dark:false, pinned_threads:[]}
  window.LocalBridge = {
    getAppMeta() { return JSON.stringify(meta) },
    setThreadPinned(id, pinned) {
      meta.pinned_threads = pinned ? [id] : []
      return true
    }
  }
  let deleted, delta, failStatus = false
  const requests = []
  callRpc = async (method, query) => {
    requests.push(method)
    if (method === 'get_status') return failStatus ? {ok:false} : {ok:true, data:{
      capture_connected:true, listener_connected:true, capture_battery_exempt:true, queued_shares:0,
      vdhost_connected:true, event_count:127, captured_today:19, unread_events:3, rule_count:4,
      retention:{days:7,max_events:50000,db_bytes:2097152}
    }}
    if (method === 'delete_event') {
      deleted = query
      return {ok:true, data:{deleted:1}}
    }
    if (method !== 'list_inbox') return {ok:false}
    const data = {total_events:127, unread_events:3,latest_id:history[0]?.id}
    if (query.group_by_thread) {
      data.threads = structuredClone([query.before_id ? chats[1] : chats[0]])
      data.has_more = !query.before_id
    } else {
      delta = query.after_id
      const rest = history.filter(m => (!query.before_id || m.id < query.before_id) && (!delta || m.id > delta))
      data.items = rest.slice(0, query.limit)
      data.has_more = rest.length > query.limit
    }
    return {ok:true, data}
  }

  const stale = refreshAll()
  meta.ipc_connected = false
  await refreshAll()
  await stale
  check(!$('#selfCheckPending.hidden') && $('#pendingText').textContent === tr('await_service') &&
    !$('#selfCheckCard').open && $('#selfCheckCollapsed.hidden') && !$('#selfCheckBadge').textContent &&
    !$('#selfCheckList').children.length && $('#swAct').disabled && $('#heroCaptured').textContent === '—',
    'disconnected state hides stale results, counts and controls')
  meta.system_lang = 'zh'
  await refreshAll()
  check($('#pendingText').textContent === tr('await_service'), 'offline status follows system language immediately')
  meta.system_lang = 'en'
  await refreshAll()
  check($('#pendingText').textContent === 'Connecting to service…', 'first English frame while disconnected')
  if ($('#shizukuCard')) {
    const st = {supported:true, binder_alive:true, attached:true, server_uid:0, permission_granted:true}
    let requestId, launches = 0, rotations = 0
    window.LocalBridge.getExternalStarterStatus = () => JSON.stringify(st)
    window.LocalBridge.startDaemonExternallyAsync = id => { requestId = id; launches++ }
    window.LocalBridge.regeneratePairingSecret = () => { rotations++; return true }
    await refreshAll()
    check($('#startStarter').disabled && !$('#secretBox'), 'no launch as root or raw pairing key in the page')
    st.server_uid = 2000
    st.permission_granted = false
    await refreshAll()
    check(!$('#grantStarter.hidden') && $('#startStarter').disabled, 'ask for Shizuku access before launch')
    st.permission_granted = true
    await refreshAll()
    $('#startStarter').click()
    $('#startStarter').click()
    check(launches === 1 && $('#startStarter').disabled, 'single launch while waiting for connection')
    window.__bridgeRpcCallback(requestId, JSON.stringify({ok:false,error:'manager_pairing_missing'}))
    check($('#shizukuDesc').textContent.includes('Pair') && !$('#startStarter').disabled, 'pairing hint on failure')
    $('#startStarter').click()
    window.__bridgeRpcCallback(requestId, JSON.stringify({ok:false,error:'manager_verification_missing'}))
    check($('#shizukuDesc').textContent.includes('deploy --mode shell') && !$('#startStarter').disabled, 'missing Manager signer hint')
    $('#startStarter').click()
    window.__bridgeRpcCallback(requestId, JSON.stringify({ok:true}))
    check($('#startStarter').disabled && $('#shizukuBadge').textContent === 'Starting', 'wait for authenticated IPC')
    regenSecret()
    window.__bridgeHandleBack()
    check(rotations === 0, 'cancel pairing reset')
    regenSecret()
    await runConfirmAction()
    check(rotations === 1 && !$('#secretBox'), 'confirmed pairing reset stays out of WebView')
  }
  meta.ipc_connected = true
  failStatus = true
  const checking = window.__bridgeRefresh()
  check($('#pendingText').textContent === tr('checking') && !$('#selfCheckCard').open, 'checking before first response')
  await checking
  check($('#pendingText').textContent === tr('check_retry') && !$('#selfCheckCard').open, 'retry without alarm')
  failStatus = false
  requests.length = 0
  await refreshAll()
  check(requests.join(',') === 'get_status' && !$('#selfCheckCollapsed.hidden') &&
    $('#selfCheckPending.hidden') && !$('#swAct').disabled, 'one status request renders overview')
  check(Array.from(all('.drawer-item'), el => el.dataset.view).join(',') === 'overview,messages,remote,system',
    'four primary destinations')
  check($('#swAct').getAttribute('aria-checked') === 'true' && $('#swCapture').classList.contains('on'),
    'quick controls show enabled activity')
  currentKill.act_paused = true
  renderKillSwitches()
  check(!$('#swAct.on') && $('#swActLabel').textContent === tr('act_paused'), 'paused control is off')
  currentKill.act_paused = false
  renderKillSwitches()
  $('#selfCheckCollapsed').click()
  check($('#view-system.active #selfCheckCard[open]') && !$('#view-overview #selfCheckList'),
    'full environment check is in settings')
  $('.drawer-item[data-view=remote]').click()
  await refreshAll()
  check($('#view-displays.active #swLockVd') && $('#view-displays.active #swVdBubble') &&
    !$('#heroAgents').offsetWidth && !$('#agentNav').offsetWidth, 'unverified shell offers only displays')
  drag($('#swVdBubble'), 138)
  check($('#navDrawer.open') && currentView === 'displays', 'shell display is the first and only remote page')
  drag($('#drawerScrim'), -140)
  window.__reviewOperations()
  await loadAgents()
  check(!requests.includes('list_agents') && !requests.includes('list_inbox') && !$('.sheet-scrim.open'),
    'unverified shell navigation issues no owner RPCs or inbox reads')
  meta.owner_controls = true
  await refreshAll()
  check($('#view-agents.active') && $('#requestsScrim.open') && !pendingNavigation,
    'authenticated shell opens the deferred pairing review')
  window.__bridgeHandleBack()
  meta.owner_controls = false
  selectView('overview')
  await refreshAll()
  openDrawer()
  $('.drawer-foot button').click()
  check(!$('#navDrawer.open') && $('#noteScrim.open') && scrollLocked(),
    'drawer opens quick note in place')
  $('#noteText').value = 'Unsent example'
  drag($('#noteHeading'), 0, 160)
  check(!$('.sheet-scrim.open') && currentView === 'overview' && !scrollLocked(),
    'dismissing note returns to originating screen')
  for (const [month, season] of [[0,'winter'], [3,'spring'], [6,'summer'], [10,'autumn']]) {
    for (const hour of [0, 6, 12, 18, 23]) {
      const sky = meadowLight(new Date(2026, month, 16, hour))
      check(sky.season === season && (hour !== 12 || sky.day === 1) &&
        (hour !== 0 || sky.day === 0), 'local time and seasons')
      const choices = storiesFor(sky)
      check(new Set(choices).size === 3, 'three distinct stories in each light')
      if (season === 'winter') {
        check(choices.includes('cottage') && choices.every(name =>
          ['cottage', 'snowman', 'sled', 'fir'].includes(name)), 'winter keeps the cat indoors')
      }
      if (season === 'summer' && hour === 0) check(choices.includes('pond'), 'summer pond at night')
      for (const story of choices) paintMeadow(heroCtx, 298, 152, sky, story, 2)
    }
  }
  const seen = new Set()
  for (const _ of stories) {
    seen.add(heroStory)
    const before = heroStory
    $('#heroStage .hero-change').click()
    check(before !== heroStory, 'tapping always changes the scene')
  }
  check(seen.size === stories.length, 'each story once per shuffle')
  const scene = heroStory
  setThemeMode('dark')
  check(document.documentElement.dataset.theme === 'dark', 'manual dark')
  setThemeMode('system')
  check(document.documentElement.dataset.theme === 'light', 'system light')
  meta.system_dark = true
  await refreshAll()
  check(document.documentElement.dataset.theme === 'dark', 'system dark')
  meta.system_dark = false
  await refreshAll()
  check(document.documentElement.dataset.theme === 'light' &&
    $('#themeSeg .active').dataset.themeMode === 'system', 'system changed')
  check($('#heroCaptured').textContent === '19' && tr('greetings').includes($('#heroGreeting').textContent),
    'overview shows daily captures and local greeting')
  check(scene === heroStory, 'theme and count updates preserve the story')
  check($('#queueBtn').disabled, 'disable clearing an empty share queue')
  for (const mode of ['zh','en']) {
    setLangMode(mode)
    check($('#tagChips button').textContent === (mode === 'zh' ? '#书摘' : '#Quote'), 'localized tags')
    check($('#inboxActions summary').getAttribute('aria-label') ===
      (mode === 'zh' ? '消息操作' : 'Message actions'), 'localized inbox menu')
  }
  renderRules([{id:'one',package:'com.tencent.mm',action:'capture_only',enabled:false,title_regex:'<img src=x>'}])
  check($('#rulesCountBadge').textContent === '0/1' && !$('#rulesList img'), 'active count and escaped filter')
  $('#rulesList .rule-actions button').click()
  check($('#ruleFilters').open && $('#ruleTitleRe').value === '<img src=x>' &&
    $('#swEnabled').getAttribute('aria-checked') === 'false', 'show existing filters and switch state')
  closeRuleSheet()
  openRuleSheet(null)
  check(!$('#ruleFilters').open && !$('#ruleTitleRe').value, 'hide unused filters')
  const presets = [...all('#presetChips button')]
  check(presets.map(b => b.dataset.pkg).join(',') === 'com.tencent.mobileqq,com.tencent.mm,',
    'offer only QQ, WeChat and custom capture rules')
  for (const preset of presets.slice(0, 2)) {
    preset.click()
    check($('#rulePkg').value === preset.dataset.pkg && preset.classList.contains('active'),
      'preset fills the package and updates selection')
  }
  for (const pkg of ['com.xingin.xhs','com.tencent.weread']) {
    $('#rulePkg').value = pkg
    $('#rulePkg').dispatchEvent(new Event('input'))
    check($('#presetChips .active') === presets[2] && $('#rulePkg').value === pkg,
      'custom packages keep their values even with a known app label')
  }
  check(!$('#ruleSheetScrim select') && all('input[name=ruleAction]').length === 3 &&
    $('input[name=ruleAction]:checked').value === 'capture_only', 'rule choices have a safe default')
  $('.rule-options input[value=ignore]').click()
  check($('input[name=ruleAction]:checked').value === 'ignore', 'radio selection')
  drag($('#rulePkg'), 0, 170)
  check($('#ruleSheetScrim.open'), 'leave text fields to the system')
  drag($('#ruleSheetTitle'), 0, 170)
  check(!$('#ruleSheetScrim.open') && !editingRuleId, 'dismiss rule editor from title')
  drag($('#topbarTitle'), 38)
  check(!$('#navDrawer.open'), 'short slow pull returns to rest')
  drag($('#topbarTitle'), 38, 2, 170, 'touchend', 40)
  check($('#navDrawer.open'), 'short flick opens drawer')
  drag($('#drawerScrim'), -106, 0, 360, 'touchcancel')
  check($('#navDrawer.open') && !$('.dragging') && !$('#drawerScrim').style.opacity, 'cancel restores drawer')
  drag($('#drawerScrim'), -38, 0, 360, 'touchend', 40)
  check(!$('#navDrawer.open'), 'flick from backdrop closes drawer')
  const title = $('#topbarTitle')
  drag(title, 58, 0, 170, 'touchend', 104)
  check($('#navDrawer.open'), 'short swipe survives sparse movement samples')
  drag($('.drawer-item'), -59, 0, 170, 'touchend', 104)
  check(!$('#navDrawer.open'), 'short left swipe closes from navigation item')
  touch(title, 'touchstart', 60, 300, 0)
  touch(title, 'touchmove', 250, 300, 150)
  touch(title, 'touchmove', 180, 300, 200)
  touch(title, 'touchend', 180, 300, 210)
  check(!$('#navDrawer.open'), 'reverse flick cancels open')
  drag($('#topbarTitle'), 105)
  check($('#navDrawer.open'), 'open navigation')
  drag($('.drawer-item'), -108)
  check(!$('#navDrawer.open'), 'close navigation')
  selectView('messages')
  await loadMessages()
  $('#createActions summary').click()
  $('#createActions [data-i18n=nav_note]').click()
  check($('#noteScrim.open') && $('#noteText').value === 'Unsent example' && !$('#createActions').open,
    'quick note draft shared between inbox and drawer')
  window.__bridgeHandleBack()
  $('#inboxActions summary').click()
  $('#storageBtn').click()
  check($('#storageScrim.open #retentionDays').value === '7' && !$('#view-system #retentionCard'),
    'storage belongs to inbox')
  $('#retentionDays').value = '8'
  $('#retentionDays').dispatchEvent(new Event('input',{bubbles:true}))
  saveRetention()
  window.__bridgeHandleBack()
  check($('#storageScrim.open') && $('#retentionDays').value === '8', 'keep storage draft when cancelling confirmation')
  window.__bridgeHandleBack()
  check(!$('.sheet-scrim.open') && $('#retentionDays').value === '7', 'drop cancelled retention change')
  $('[data-pane=rules]').click()
  check($('#view-rules.active') && $('.drawer-item[data-view=messages].active') &&
    $('#inboxTabs [data-pane=rules][aria-current]'), 'rules share the inbox')
  $('[data-pane=messages]').click()
  await loadMessages()
  check(all('.conv-row').length === 2 && !$('.conv-title img'), 'complete list with escaped preview')
  check($('#msgSummaryText').textContent.includes('127 messages'), 'matching message count')
  drag($('#msgSearch'), -180)
  drag($('#msgFilterRow .chip'), -180)
  drag($('#msgSummaryText'), -42)
  drag($('#inboxTabs'), -145, 0, 205, 'touchcancel')
  check(currentView === 'messages' && !$('.dragging') && !$('#navDrawer.open'),
    'native inputs, horizontal filters, short drags and cancelled swipes stay in the inbox')
  touch(title, 'touchstart', 310, 260, 0)
  touch(title, 'touchmove', 95, 260, 140)
  check($('#inboxTabs.dragging') && $('#view-messages.active') &&
    (reduceMotion.matches || ($('#view-rules.paging').inert && $('#view-messages').style.transform)),
    'track adjacent page without selecting it prematurely')
  touch(title, 'touchmove', 178, 260, 195)
  touch(title, 'touchend', 178, 260, 200)
  check(currentView === 'messages', 'reverse flick cancels the page switch')
  drag($('.conv-row'), -160, 4, innerWidth - 40)
  check($('#view-rules.active') && !revealedRow && !$('#navDrawer.open'), 'right margin changes pages')
  drag($('#view-rules'), -155)
  check(currentView === 'rules' && !$('#navDrawer.open'), 'last page does not wrap')
  drag($('#view-rules'), 235)
  check($('#view-messages.active') && !$('#navDrawer.open'), 'right swipe steps back a single page')
  const inboxHeader = trackHeader('#inboxTabs')
  drag(title, 150)
  check($('#navDrawer.open') && !$('.paging,.view-panel[inert]'), 'second right swipe opens drawer')
  inboxHeader('behind the drawer')
  drag($('#drawerScrim'), -130)
  inboxHeader('after dismissing the drawer')
  check(currentView === 'messages' && !$('#navDrawer.open'), 'swipe from drawer returns to first page')
  await loadMessages()
  const virtualChats = Array.from({length:79}, (_, i) => ({...conversationRows()[0],key:String(i)}))
  renderConversationList(virtualChats)
  window.scrollTo(0, document.documentElement.scrollHeight)
  updateVirtualWindow()
  check(all('.conv-row').length === 72 && $('.conv-swipe:last-child').dataset.tkey === '78', 'list tail')
  window.scrollTo(0, 0)
  updateVirtualWindow()
  check($('.conv-swipe').dataset.tkey === '0', 'list head')
  renderMessagesView(false)
  check(!$('#msgHint'), 'no gesture hint in conversation list')
  check(!document.body.innerText.includes('Load More'), 'no manual pagination')
  checkCover($('.conv-swipe'))
  drag($('.conv-row'), -80, 0, 170, 'touchcancel')
  checkCover($('.conv-swipe'))
  $('#inboxActions summary').click()
  check($('#inboxActions').open, 'show inbox actions')
  window.__bridgeHandleBack()
  check(!$('#inboxActions').open && currentView === 'messages', 'back closes only the menu')
  $('#inboxActions summary').click()
  $('#inboxActions [data-i18n="btn_clear_read"]').click()
  check($('#confirmSheetScrim.open') && !$('#inboxActions').open, 'confirm before clearing read messages')
  closeConfirm()
  $('#dateButton').click()
  check(!$('#dateRange.hidden') && $('#dateButton').getAttribute('aria-expanded') === 'true', 'expand dates')
  $('#dateButton').click()
  drag($('.conv-row'), 22, 145)
  check(!revealedRow, 'vertical scroll')
  drag($('.filter-strip button'), 105)
  check(!$('#navDrawer.open'), 'horizontal filters keep native scrolling')
  drag($('.conv-row'), 108, 0, 40)
  check($('#navDrawer.open') && !revealedRow, 'left edge priority')
  closeDrawer()
  drag(all('.conv-title')[1], 100)
  check($('.conv-swipe[data-side="pin"]'), 'swipe right')
  checkCover($('.conv-swipe[data-side="pin"]'), 'pin')
  $('.conv-swipe[data-side="pin"] .pin').click()
  check(meta.pinned_threads[0] === keys[1] && $('.conv-swipe').dataset.tkey === keys[1], 'persist and sort pin')
  await refreshAll()
  check($('.pinned .pin').textContent.trim() === 'Unpin', 'reload pin')
  checkCover($('.pinned'))
  drag($('.conv-row'), -115)
  checkCover($('.pinned'), 'delete')
  drag($('.conv-row'), 14)
  checkCover($('.pinned'), 'delete')
  drag($('.conv-row'), 60)
  checkCover($('.pinned'))
  drag($('.conv-row'), -115)
  check(!deleted && $('.conv-swipe[data-side="delete"]'), 'swipe only reveals action')
  $('.conv-swipe[data-side="delete"] .delete').click()
  check(!deleted && $('#confirmSheetScrim.open'), 'confirmation')
  closeConfirm()
  check(!deleted, 'cancel')
  await openMsgThread(keys[0])
  check($('#inboxTabs.hidden') && $('#inboxTools.hidden'), 'thread keeps its own actions')
  check(all('.chat-row').length === 126 && $('.bubble-text').textContent === 'Full message 3', 'auto history')
  check(document.documentElement.scrollHeight - innerHeight - scrollY < 4, 'initial scroll position')
  const trackRead = callRpc
  const readCalls = []
  callRpc = async (method,args) => {
    if (method !== 'set_inbox_read') return trackRead(method,args)
    readCalls.push(args)
    return {ok:true,data:{unread_events:1}}
  }
  lastCheckStatus.owner_read = true
  renderMessagesView(true)
  openDrawer()
  await new Promise(resolve => setTimeout(resolve,750))
  check(!readCalls.length,'a covered thread must stay unread')
  closeDrawer()
  await new Promise(resolve => setTimeout(resolve,850))
  check(readCalls.length===1 && readCalls[0].op==='visible' && readCalls[0].ids.includes(128) &&
    !readCalls[0].ids.includes(3) && readCalls[0].thread_id===keys[0] && cachedUnreadCount===1,
    'only visible messages become read, prefetched history is untouched')
  check(!$('#threadRead.hidden') && !$('#threadRead').getAttribute('aria-label').includes('undefined'),
    'thread read control has an accessible name')
  await markThreadRead()
  check(readCalls[1].op==='thread' && readCalls[1].read===false && readCalls[1].through_id===128,
    'mark unread uses the observed chat and snapshot')
  markAllRead()
  check($('#confirmSheetScrim.open'), 'confirm all across filtered results')
  await runConfirmAction()
  check(readCalls[2].op==='all' && readCalls[2].through_id===128 && !deleted,
    'mark all does not clear history')
  callRpc=trackRead
  lastCheckStatus.owner_read=false
  await openMsgThread(keys[0])
  const threadHeader = trackHeader('.thread-bar')
  openDrawer()
  threadHeader('over a scrolled conversation')
  closeDrawer()
  threadHeader('after closing the drawer')
  history.unshift(event(129))
  chats[0].latest = history[0]
  chats[0].count++
  chats[0].unread++
  await loadMessages()
  check(delta === 128 && msgItems.length === 127, 'incremental refresh')
  closeMsgThread()
  history.splice(0, history.length, ...Array.from({length:10000}, (_, i) => event(10002-i)))
  chats[0].count = history.length
  chats[0].latest = history[0]
  await loadMessages()
  await openMsgThread(keys[0])
  check(msgItems.length === 10000 && all('.chat-row').length <= 144, 'bounded 10k history')
  check($('.chat-row:last-child').dataset.mid === '10002', 'newest visible')
  window.scrollTo(0, 0)
  updateVirtualWindow()
  check($('.chat-row').dataset.mid === '3', 'oldest reachable')
  window.scrollTo(0, document.documentElement.scrollHeight)
  updateVirtualWindow()
  check($('.chat-row:last-child').dataset.mid === '10002', 'return to newest')
  closeMsgThread()
  msgFilter = 'groups'
  $('#dateStart').value = '2026-10-02'
  $('#dateEnd').value = '2026-10-03'
  $('#msgSearch').value = 'Alice'
  const q = buildInboxQuery()
  check(q.query === 'Alice' && q.source === 'notification' && q.is_group && q.until_ms > q.since_ms,
    'sender, group and time filters')
  msgFilter = 'contacts'
  check(buildInboxQuery().is_group === false, 'contacts')
  msgFilter = 'all'
  $('#dateStart').value = $('#dateEnd').value = $('#msgSearch').value = ''
  promptDeleteThread(keys[1])
  await runConfirmAction()
  check(deleted.thread_id === keys[1] && Object.keys(deleted).length === 1, 'single thread selector')
  check(!meta.pinned_threads.length, 'clear pin on delete')
  renderRetention({days:7,max_events:50000,db_bytes:2097152})
  check($('#storageUsed').textContent === '2.0 MiB', 'storage')
  saveRetention()
  check($('#confirmSheetScrim.open'), 'retention confirmation')
  closeConfirm()
  const invite = 'prism-mcp://pair/192.168.1.12:32100/laptop/' + 'ab'.repeat(48) + '/' +
    (Math.floor(Date.now()/1000)+60) + '/' + 'ce'.repeat(32)
  window.__bridgeInvite(invite)
  check(!$('#confirmSheetScrim.open') && pendingNavigation, 'deep link waits for a verified Manager')
  meta.owner_controls = true
  await refreshAll()
  check($('#confirmSheetScrim.open') && $('#confirmSheetScrim').textContent.includes('Pair only') &&
    !requests.includes('pair_agent'), 'cold shell invite requires a separate pair-only decision')
  closeConfirm()
  meta.owner_controls = false
  meta.local_uds = true
  await refreshAll()
  window.__bridgeInvite(invite)
  check($('#confirmSheetScrim.open') && $('#confirmTitle').textContent.includes('laptop'), 'pairing consent')
  closeConfirm()
  await loadAgents()
  const queue = [{name:'<img src=x>',sha384:'cd'.repeat(48),request:'ab'.repeat(32),seconds:52,
                    operation:{kind:'session',tool:'manage_virtual_display'}}]
  for (const [tool, label] of [['batch','Run a batch'], ['handoff','Display handoff'],
      ['ack_shared_messages','Confirm subscription progress']]) {
    renderOperations([{...queue[0], operation:{kind:'session', tool}}])
    check($('#requestCount').textContent === '1' && $('#operationList').textContent.includes(label) &&
      $('#operationList .btn-primary'), 'show a session starting with ' + tool)
    check($('#operationList').textContent.includes('existing permissions') &&
      !$('#operationList').textContent.includes('can control its own displays'),
      'approval copy must not promise capabilities beyond the grant')
  }
  renderOperations([{...queue[0], operation:{kind:'tap', x:1, y:2, display_id:3, package:'org.example.demo',
    long_press_ms:120, keyword:'Delete <img src=x>'}}])
  check(!$('#operationList img') && $('#operationList').textContent.includes('Delete') &&
    $('#operationList').textContent.includes('120 ms'), 'sensitive operation details are escaped')
  const agent = {name:'workstation',policy_revision:'7',sha384:'bc'.repeat(48),policy:{approval:'phone'}}
  const inventory = {managed:true,phone_approval:true,operations:[],pending:[],agents:[],server_sha384:'ab'.repeat(48)}
  {
    const earlier = callRpc
    let savedLan = null
    const lan = {...inventory,lan_addresses:['192.168.16.1:8765','10.0.0.8:8765']}
    callRpc = async (name,args) => { savedLan = {name,args}; return {ok:true,data:inventory} }
    renderAgents(lan)
    $('#phoneService button[data-addr]').click()
    check(!savedLan && !$('#confirmLan input[type=checkbox]').checked && all('#confirmLan input[type=radio]').length === 2,
      'LAN discovery defaults off with a fresh choice of addresses')
    $('#confirmLan input[type=checkbox]').click()
    await runConfirmAction()
    check(!savedLan && $('#confirmOkBtn').disabled && !$('#confirmLan input[type=radio]:checked'),
      'switching on discovery cannot pick a network for the owner')
    all('#confirmLan input[type=radio]')[1].click()
    await runConfirmAction()
    check(savedLan.name === 'start_lan' && savedLan.args.address === lan.lan_addresses[1] && savedLan.args.discover &&
      !$('#confirmLan input'), 'only explicitly selected LAN starts')
    const active = {...lan,lan:lan.lan_addresses[1],lan_discovery:true}
    selectView('system')
    renderAgents(active)
    const emptyHeight = $('#phoneService').offsetHeight
    check($('.lan-peers').textContent.includes('No LAN connections'), 'no peers on a listening phone')
    const peers = Array.from({length:12},(_,i) => ({...agent,name:'peer-'+i,online:true,lan_connected:true}))
    renderAgents({...active,agents:[...peers,{...agent,online:true,lan_connected:false}]})
    check(emptyHeight > 0 && all('.lan-peers span').length === peers.length && $('#phoneService').offsetHeight === emptyHeight &&
      $('.lan-peers').scrollWidth > $('.lan-peers').clientWidth, 'only LAN peers in a stable scrollable row')
    check($('#agentList .agent-state').textContent === 'LAN', 'per-agent LAN indicator')
    drag($('.lan-peers span'), 148)
    check(!$('#navDrawer.open'), 'horizontal peer scrolling does not open navigation')
    renderAgents({...active,agents:[{...agent,online:true}]})
    check(!$('.lan-peers'), 'older daemons have unknown transport')
    selectView('agents')
    $('#phoneService button[data-addr]').click()
    await runConfirmAction()
    check(savedLan.name === 'stop_lan', 'stop LAN without changing pairing')
    renderAgents({...inventory,lan_addresses:[lan.lan_addresses[0]]})
    $('#phoneService button[data-addr]').click()
    await runConfirmAction()
    check(savedLan.name === 'start_lan' && savedLan.args.address === lan.lan_addresses[0] && !savedLan.args.discover,
      'single address can start without discovery')
    renderAgents(lan)
    $('#phoneService button[data-addr]').click()
    closeConfirm()
    check(!$('#confirmOkBtn').disabled, 'cancelled LAN choice does not block later confirmations')
    renderAgents({...inventory,lan_addresses:[],last_lan:'10.0.0.1:8765'})
    check(!$('#phoneService button[data-addr]'), 'stale last address never offered')
    const reviewed = {address:lan.lan_addresses[0],review:'ab'.repeat(16)}
    let finishReview
    const reviewedLan = {...lan,lan_resume:false}
    const openLan = () => {
      renderAgents(reviewedLan)
      $('#phoneService button[data-addr]').click()
    }
    const auto = () => $('#confirmLan [data-resume]')
    callRpc = (name,args) => {
      if (name==='inspect_wifi') return new Promise(resolve => { finishReview=resolve })
      savedLan={name,args}
      return Promise.resolve({ok:true,data:inventory})
    }
    openLan()
    const stale=finishReview
    closeConfirm()
    openLan()
    stale({ok:true,data:reviewed})
    await Promise.resolve()
    check(auto().disabled && !auto().checked && $('#confirmLan [data-wifi-hint]').textContent.includes('Checking'), 'closed review cannot arm a second dialog')
    finishReview({ok:true,data:reviewed})
    await Promise.resolve()
    check(auto().disabled && $('#confirmOkBtn').disabled && !$('#confirmLan').innerHTML.includes(reviewed.review),
      'inspection cannot choose an interface and the review handle stays out of markup')
    const radio=all('#confirmLan input[type=radio]')
    radio[0].click()
    check(!auto().disabled && !auto().checked, 'resume requires opt in')
    auto().click()
    radio[1].click()
    check(auto().disabled && !auto().checked, 'changing address resets opt in')
    radio[0].click()
    auto().click()
    await runConfirmAction()
    check(savedLan.name==='start_lan' && savedLan.args.wifi_review===reviewed.review && savedLan.args.address===reviewed.address &&
      savedLan.args.discover===false, 'discovery independent of Wi-Fi resume')
    openLan()
    finishReview({ok:true,data:{}})
    await Promise.resolve()
    all('#confirmLan input[type=radio]')[0].click()
    check(auto().disabled && !$('#confirmOkBtn').disabled && $('#confirmLan [data-wifi-hint]').textContent.includes('manually'),
      'unavailable inspection leaves manual enable usable')
    await runConfirmAction()
    check(!('wifi_review' in savedLan.args), 'no implicit Wi-Fi grant')
    renderAgents({...inventory,lan_addresses:[],lan_resume:true})
    check($('#phoneService').textContent.includes('Waiting for Wi-Fi'), 'waiting state visible even without an address')
    $('#phoneService button[data-addr]').click()
    await runConfirmAction()
    check(savedLan.name==='stop_lan' && !Object.keys(savedLan.args).length, 'cancel offline without a stale address')
    callRpc = earlier
  }
  const many = Array.from({length:32}, (_,i) => ({...agent, name:'device-'+i, online:true}))
  const top = selector => $(selector).getBoundingClientRect().top
  renderAgents(inventory)
  const pairingTop = top('.access-toolbar')
  renderAgents({...inventory,agents:many,operations:queue})
  check(top('.access-toolbar') === pairingTop && $('#agentList').children.length && !$('#view-agents .agent-server') &&
    $('#view-system .agent-server'), 'growing the agent list does not move pairing or server settings')
  $('#operationBanner').click()
  check($('#requestsScrim.open .approval-request') && !$('#view-agents .approval-request'), 'approvals open separately')
  window.__bridgeHandleBack()
  selectView('overview')
  await refreshAll()
  renderAgents(inventory)
  const anchors = ['#swCapture','#swAct','#selfCheckCollapsed']
  const fixed = anchors.map(top)
  renderAgents({...inventory,agents:many,operations:queue})
  const activity = $('#activityRows')
  check(fixed.every((pos,i) => pos === top(anchors[i])) &&
    activity.clientHeight > 0 && activity.scrollHeight > activity.clientHeight &&
    $('#heroAgents').textContent === '32', 'overview activity scrolls within bounds, controls stay still')
  const activityWidth = activity.clientWidth
  let lastScroll = performance.now()
  const recordScroll = () => { lastScroll = performance.now() }
  activity.addEventListener('scroll', recordScroll)
  activity.dispatchEvent(new Event('scroll'))
  check(activity.classList.contains('scrolling') && !$('#accessScrim .access-body.scrolling'),
    'only the scrolling list reveals a scrollbar')
  // Chromium may deliver a pending layout scroll after the synthetic event.
  // The idle timer starts over on that last event.
  const deadline = performance.now() + 2000
  while (performance.now() - lastScroll < 750 && performance.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 50))
  }
  activity.removeEventListener('scroll', recordScroll)
  check(!activity.classList.contains('scrolling') && activity.clientWidth === activityWidth,
    'idle scrollbar hides without resizing the list')
  activity.scrollTop = 120
  const activeRow = activity.children[3]
  activeRow.focus({preventScroll:true})
  const agentRow = $('#agentList .agent-line')
  renderAgents({...inventory,agents:many})
  check(activity.scrollTop === 120 && document.activeElement === activeRow &&
    agentRow === $('#agentList .agent-line'), 'unchanged inventory preserves scroll, focus and touch targets')
  check($('#heroCaptured').textContent === '19' && !$('#view-overview').innerText.includes('Full message'),
    'overview uses totals without chat content')
  $('#heroDisplays').click()
  await refreshAll()
  const switchTop = top('#swLockVd')
  renderVdList([1,2,3].map(id => ({display_id:id,active:true,name:'Display '+id})))
  check($('#view-displays.active') && top('#swLockVd') === switchTop && top('#vdActiveList') > top('#swVdBubble') &&
    all('.vd-row').length === 3, 'more displays cannot push preferences down')
  const displayButton = $('.vd-row button')
  $('#vdHeader').click()
  renderVdList(lastDisplays)
  check(!$('#vdCard').open && !displayButton.checkVisibility() && displayButton === $('.vd-row button'),
    'polling keeps displays collapsed and retains unchanged controls')
  $('#vdHeader').click()
  check($('#vdCard').open && displayButton.checkVisibility(), 'displays reopen')
  renderVdList([])
  drag($('#swLockVd'), 146, 3)
  check(currentView === 'agents' && !$('#navDrawer.open'), 'right swipe from displays returns to agents')
  await loadAgents()
  renderAgents({...inventory,agents:many})
  window.scrollTo(0, 230)
  drag($('#agentList .agent-line'), -160, 2, 240)
  check(currentView === 'displays' && scrollY === 0 && !$('#accessScrim.open'),
    'agent swipe switches to displays without opening the agent')
  drag($('#remoteTabs'), 44, 2, 90, 'touchend', 42)
  check(currentView === 'agents' && scrollY === 230 && !$('#navDrawer.open'),
    'flick restores independent agent scroll position')
  const scrolledTabs = trackHeader('#remoteTabs')
  openAccessSheet(0)
  scrolledTabs('over the scrolled agent list')
  closeAccessSheet()
  scrolledTabs('after closing the agent editor')
  window.scrollTo(0,0)
  await loadAgents()
  const centerY = el => {
    const rect = el.getBoundingClientRect()
    return rect.top + rect.height / 2
  }
  for (const online of [false,true]) {
    renderAgents({managed:true, phone_approval:true, operations:[], pending:[],agents:[{...agent,online}]})
    const row = $('#agentList .agent-line')
    const state = $('.agent-state')
    check(state.textContent === (online ? 'Connected' : 'Idle'), 'report the authenticated connection')
    check(row.offsetWidth > 0 && row.scrollWidth === row.clientWidth &&
      [state,$('#agentList .agent-copy'),$('#agentList .agent-line > .glyph')].every(el => Math.abs(centerY(el)-centerY(row)) < 1),
      'agent state, text block and arrow centered on the same row')
  }
  renderAgents({managed:true, phone_approval:true, split_permissions:true, conversation_sharing:true, message_subscriptions:true, resolved_groups:true, operations:queue,
    pending:[{name:'new',sha384:'ef'.repeat(48)}], server_sha384:'ab'.repeat(48), agents:[{
    name:'desktop',policy_revision:'32',sha384:'cd'.repeat(48),online:true,last_ms:Date.now(),
    displays:[{id:1,package:'<img src=x>'}],policy:{packages:['org.example.chat'],auto_renew:true}
  }]})
  check($('#agentList .agent-line').textContent.includes('desktop'), 'paired identity')
  check(!$('#operationList img') && $('#operationList .btn-primary').textContent.includes('10'),
    'escaped one-session request')
  check(!$('.agent-server details').open && $('.agent-server code').textContent.replace(/\s/g, '') ===
    'ab'.repeat(48), 'server fingerprint remains available on demand')
  check(!$('#view-agents select') && !$('#accessScrim select'), 'no browser-select popups')
  $('#addAgent').click()
  check($('#accessTitle').textContent==='Pair' && $('#accessSubtitle').textContent.includes('Prism Gateway'),
    'invitation entry explains the desktop step')
  check($('#pairApproval .approval-mode:checked').value === 'phone', 'new pairing defaults to phone')
  $('#inviteCode').value = 'example'
  drag($('#accessScrim .sheet-handle'), 0, 170)
  check(!$('#accessScrim.open') && !$('#inviteCode').value, 'handle dismisses and clears pairing code')
  openAccessSheet('pair')
  window.__bridgeHandleBack()
  check(!$('#accessScrim.open') && !scrollLocked(), 'back closes editor')
  drag($('#agentList .agent-line'), 115, 8)
  check($('#navDrawer.open') && !$('#accessScrim.open'), 'navigation can start from agent row')
  closeDrawer()
  const body = $('#accessScrim .access-body')
  body.style.maxHeight = '170px'
  $('#agentList .agent-line').click()
  check(!$('.agent-apps img') && $('.agent-apps').textContent.includes('<img src=x>'), 'active app text is escaped')
  body.scrollTop = 80
  check(body.scrollTop > 0, 'scrollable editor')
  drag(body, 0, 140)
  check($('#accessScrim.open') && !$('.dragging'), 'scroll before dismissing')
  drag($('#accessTitle'), 0, 140, 170, 'touchcancel')
  check($('#accessScrim.open') && !$('#accessScrim .access-sheet').style.transform, 'cancelled sheet drag')
  drag($('#accessTitle'), 0, 145)
  check(!$('#accessScrim.open'), 'fixed heading dismisses scrolled editor')
  $('#agentList .agent-line').click()
  drag(body, 120, 5)
  drag(body, 0, 32)
  check($('#accessScrim.open') && !$('#navDrawer.open'), 'short pull and horizontal gestures stay in editor')
  body.scrollTop = 70
  touch(body, 'touchstart', 160, 200, 0)
  check(touch(body, 'touchmove', 160, 240, 40), 'native scroll enabled')
  body.scrollTop = 0
  touch(body, 'touchmove', 160, 280, 90)
  check(!touch(body, 'touchmove', 160, 330, 130), 'pull takes over at the top')
  check($('#accessScrim .access-sheet').style.transform.includes('44px') &&
    Number($('#accessScrim').style.getPropertyValue('--shade')) < 1, 'only the extra distance moves sheet and fades backdrop')
  touch(body, 'touchend', 160, 330, 135)
  check(!$('#accessScrim.open') && !$('.dragging') && !scrollLocked(),
    'short flick at top closes and unlocks')
  body.style.maxHeight = ''
  $('#agentList .agent-line').click()
  check($('#accessScrim.open') && scrollLocked(), 'access sheet opened')
  check(all('.agent-policy .limited').length === 1 && $('.agent-policy .limited').checked &&
    $('.agent-policy .renew').checked, 'agent policy retained')
  check($('#enrollmentList .approval-mode:checked').value === 'phone' &&
    $('.agent-policy .approval-mode:checked').value === 'phone' && $('#saveAccessBtn').disabled &&
    !$('.approval-mode[value=desktop]'), 'phone confirmation replaces desktop prompts for every pairing')
  const policyCard = $('.agent-policy')
  check($('.acknowledge').disabled && !$('.acknowledge').checked &&
    all('.display-access').length===3 && all('.agent-policy .approval-mode').length === 2,
    'separate screen, progress and action controls')
  check(policyCard.scrollWidth===policyCard.clientWidth &&
    Array.from(all('.permission-block .segmented')).every(row=>row.scrollWidth===row.clientWidth),
    'permission groups fit compact screens')
  const originalRpc = callRpc
  const grant = 'r_'+'a'.repeat(32)
  const priorDelete=deleted
  const subCalls=[]
  const example={subscription:'default',revision:'s1',last_ack_ms:0,pending:3,paused:false,unavailable:0,
    conversations:[{conversation_id:grant,pending:3,gap:true}]}
  callRpc=async (method,q)=>{
    check(method==='manage_subscriptions' && q.sha384===editingAgent.sha384,'bind to the current policy card')
    subCalls.push(q)
    return {ok:true,data:{available:[{conversation_id:grant,title:'Synthetic <img src=x> chat',app:'Example',package:'org.example.chat'}],
      limit:8,subscriptions:q.op==='list'||q.op==='delete'?[]:[{...example,paused:q.op==='pause'}]}}
  }
  await openSubscriptions($('.agent-policy .share-entry:not([data-ids])'))
  check($('#accessScrim.open.covered') && $('#agentEditor').offsetHeight && $('#bindingScrim.open #subscriptionPanel') && !$('.subscription-row') && scrollLocked(),
    'manual opt in, no implicit subscriptions')
  subscriptionForm()
  check($('#subscriptionName').value==='default' && $('.sub-start button.active').textContent==='From now' &&
    !$('#subscriptionPanel img') && $('#subscriptionPanel .share-option strong').textContent.includes('<img'),
    'subscription defaults to now and escapes captured titles')
  check($('#subscriptionPanel').scrollWidth === $('#subscriptionPanel').clientWidth,'subscription form fits the sheet')
  await saveSubscription()
  check(subCalls[1].start==='now' && subCalls[1].op==='create' && subCalls[1].threads.join()===grant &&
    $('.subscription-row').textContent.includes('3 pending') && $('.subscription-warning'),
    'create only the selected grant and show loss warning')
  $('.subscription-row summary').click()
  check($('#subscriptionPanel').scrollWidth === $('#subscriptionPanel').clientWidth && !$('.sub-rename'),
    'subscription actions fit and older daemons hide rename')
  await updateSubscription(0)
  check(subCalls[2].revision==='s1' && $('.subscription-row b').textContent==='Paused','pause with revision')
  await updateSubscription(0)
  subscriptionForm(0)
  check($('#subscriptionPanel .binding-chats li') && !$('#subscriptionPanel input[type=checkbox]'),
    'reset lists fixed chats without disabled inputs')
  $('.sub-start button:last-child').click()
  saveSubscription()
  check($('#confirmSheetScrim.open') && subCalls.length===4,'reset must be confirmed')
  await runConfirmAction()
  check(subCalls[4].op==='reset' && subCalls[4].start==='history','reset includes retained history by choice')
  {
    const extra='r_'+'d'.repeat(32), other='c_'+'e'.repeat(32)
    const data=subscriptionPage.data
    data.available.push({conversation_id:extra,title:'Second'},{conversation_id:other,title:'Unrelated'})
    const item={...example,revision:'s2',pending:2101,paused:true,
      conversations:[...example.conversations,{conversation_id:extra,pending:2098,gap:false}]}
    function expanded(row) {
      data.subscriptions=[row]
      renderSubscriptions()
      $('.subscription-row summary').click()
      return $('.sub-skip')
    }
    for (const blocked of [{pending:0},{unavailable:1},{unavailable:undefined},
        {conversations:[{conversation_id:'missing',pending:2101}]}]) {
      check(expanded({...item,...blocked}).disabled,'skip requires pending messages and the entire selection')
      skipBacklog(0)
      check(!$('#confirmSheetScrim.open'),'no partial reset on hidden or missing chats')
    }
    resolvedLang='zh'
    const cn=expanded(item)
    check(cn.textContent==='跳过积压' && !cn.disabled,'localized shortcut available while paused')
    cn.click()
    check($('#confirmTitle').textContent.includes('default') && $('#confirmDesc').textContent.includes('2101') &&
      $('#confirmDesc').textContent.includes('2 个会话') && $('#confirmDesc').textContent.includes(editingAgent.name),
      'identify subscription, agent and impact before skipping')
    closeConfirm()
    check(subCalls.length===5,'cancelling leaves progress unchanged')
    resolvedLang='en'
    const skip=expanded(item)
    check(skip.textContent==='Skip backlog' && skip.offsetHeight>=42 &&
      $('#subscriptionPanel').scrollWidth===$('#subscriptionPanel').clientWidth,'backlog shortcut fits narrow screens')
    skip.click()
    check($('#confirmDesc').textContent.includes('All clients') && $('#confirmDesc').textContent.includes('2 chats'),
      'confirmation explains shared progress')
    data.subscriptions=[{...item,revision:'s3'}]
    await runConfirmAction()
    check(subCalls.length===5,'ignore a stale backlog confirmation')
    expanded(item).click()
    await runConfirmAction()
    const q=subCalls[5]
    check(subCalls.length===6 && q.op==='reset' && q.name==='default' && q.revision==='s2' &&
      q.start==='now' && q.threads.join()===[grant,extra].join() && deleted===priorDelete,
      'one owner reset uses only the original selection and exact revision')
  }
  updateSubscription(0,true)
  await runConfirmAction()
  check(subCalls[6].op==='delete' && !$('.subscription-row') && deleted===priorDelete,'remove only progress')
  window.__bridgeHandleBack()
  check(!subscriptionPage && !$('#bindingScrim.open') && $('#accessScrim.open:not([inert])') && scrollLocked(),
    'return from subscriptions to the agent without dismissing the sheet')
  const fetchOptions = async (method, q) => {
    check(method === 'list_inbox' && q.group_by_thread && q.source === 'notification', 'only notification summaries')
    const item = (id, key, app, title) => ({thread_id:key.repeat(32),latest:{
      id, package:app, app_label:app, title, text:'private preview', source:'notification', is_group:q.is_group
    }})
    return {ok:true, data:{threads:q.is_group
      ? q.before_id ? [item(4,'b','org.example.other','Blocked')] : [item(7,'a','org.example.chat','Test <img src=x> group')]
      : [item(2,'a','org.example.chat','Test contact')],has_more:q.is_group && !q.before_id}}
  }
  const shareButton = $('.share-entry')
  check(shareButton && !shareButton.dataset.ids, 'no conversations shared by default')
  const mixedTitle = 'Sample <img src=x> room'
  const unmarked = 'c_'+'a'.repeat(32)
  const previous = 'g_'+'a'.repeat(32)
  callRpc = async (method, q) => {
    check(!$('.share-option'), 'no partial rows while loading both types')
    return {ok:true, data:{threads:[{thread_id:'a'.repeat(32), count:q.is_group ? 24 : 3, latest:{
      id:q.is_group ? 7 : 9, package:'org.example.chat', app_label:'Lab', title:mixedTitle,
      source:'notification', is_group:q.is_group
    }}]}}
  }
  await openSharePicker(shareButton)
  check(all('.share-option').length === 1 && $('.share-option strong').textContent === mixedTitle &&
    !$('#shareOptions img') && all('.share-option input').length === 1 &&
    $('.share-option .access-sub').textContent === 'Lab · Group',
    'one group, one checkbox even when the latest notification lacks the group marker')
  check($('.share-option input').value === grant &&
    $('#shareOptions').scrollWidth === $('#shareOptions').clientWidth && $('.share-option').clientHeight >= 44,
    'group fits on a single tappable row')
  $('.share-option').click()
  $('#shareSearch').value = 'sample'
  $('#shareSearch').dispatchEvent(new Event('input',{bubbles:true}))
  check(all('.share-option input:checked').length === 1 && $('.share-option input:checked').value === grant,
    'filter preserves the single group selection')
  $('#shareDone').click()
  check(shareButton.dataset.ids === grant && !shareButton.dataset.ids.includes(unmarked),
    'group selection never grants the entire contact history')
  await openSharePicker(shareButton)
  check($('.share-option input').checked, 'restore group draft')
  $('#clearShared').click()
  $('#shareDone').click()
  shareButton.dataset.ids = previous
  await openSharePicker(shareButton)
  check(all('.share-option').length === 1 && $('.share-option input').checked, 'old marked-only grant is visible')
  $('#shareDone').click()
  check(shareButton.dataset.ids === previous, 'opening and closing the picker never widens existing access')
  await openSharePicker(shareButton)
  $('.share-option input').click()
  $('#shareDone').click()
  check(!shareButton.dataset.ids, 'old group access is revocable from the same checkbox')
  shareButton.dataset.ids = unmarked
  await openSharePicker(shareButton)
  check(!$('.share-option input:checked') && $('#shareOptions .missing-chats') &&
    !$('#shareOptions').textContent.includes('Chat unavailable') && !$('#shareOptions').textContent.includes(unmarked.slice(-8)) &&
    !$('#shareSubtitle').textContent.includes('1 selected'), 'unlisted contact never selects a group or appears as a fake chat')
  $('#shareDone').click()
  check(shareButton.dataset.ids===unmarked, 'an absent grant stays untouched by default')
  await openSharePicker(shareButton)
  $('#shareOptions .missing-chats button').click()
  check(!$('#shareOptions .missing-chats') && !$('.share-option input:checked'), 'remove a missing grant without reissuing it')
  window.__bridgeHandleBack()
  check(shareButton.dataset.ids===unmarked,'cancelling discards the cleanup')
  await openSharePicker(shareButton)
  $('#shareOptions .missing-chats button').click()
  $('#shareDone').click()
  check(!shareButton.dataset.ids, 'only explicit cleanup removes the missing grant from the draft')
  const duplicateMock=callRpc
  const removed='c_'+'9'.repeat(32)
  shareButton.dataset.ids=[grant,removed].join()
  callRpc=async(method,q)=>q.is_group ? fetchOptions(method,q) : {ok:false}
  await openSharePicker(shareButton)
  check($('#shareDone').disabled && $('#clearShared').disabled && !$('#shareOptions .missing-chats') &&
    !$('#shareOptions input') && $('#shareOptions').textContent.includes('Could not load'),
    'a partial snapshot never produces deleted chats or editable grants')
  window.__bridgeHandleBack()
  callRpc=fetchOptions
  await openSharePicker(shareButton)
  check($('#shareSubtitle').textContent.includes('1 selected') && $('#shareOptions .missing-chats') &&
    !$('#shareOptions').textContent.includes(removed.slice(-8)), 'count only listed chats after both classifications load')
  $('#shareSearch').value='nomatch'
  renderShareOptions()
  check(!$('#shareOptions .missing-chats') && $('#shareSubtitle').textContent.includes('1 selected'),
    'filtering does not change retained grants or offer hidden cleanup')
  $('#shareDone').click()
  check(chosenThreads(shareButton).includes(grant) && chosenThreads(shareButton).includes(removed),'a search is not a revocation')
  shareButton.dataset.ids=''
  callRpc=duplicateMock
  const sample = {pkg:'org.example.chat',title:mixedTitle,id:grant}
  const separate = [sample, {...sample,id:'c_'+'b'.repeat(32)}, {...sample,id:unmarked,pkg:'org.other'}]
  check(shareCards(new Map(separate.map(row => [row.id,row]))).length === 3,
    'matching titles cannot combine different apps or thread IDs')
  resolvesGroups = false
  await openSharePicker(shareButton)
  check(all('.share-option input').length === 1 && $('.share-option input').value === previous,
    'older daemon offers only the marked-only group grant')
  window.__bridgeHandleBack()
  resolvesGroups = true
  callRpc = fetchOptions
  await openSharePicker(shareButton)
  check(all('.share-option').length === 3 && all('.share-option input:disabled').length === 1 &&
    !$('#shareOptions img') && !$('#shareOptions').textContent.includes('private preview'), 'scope, escaped titles and no previews')
  check($('#sharePicker').scrollWidth === $('#sharePicker').clientWidth && $('#shareOptions').clientHeight > 0,
    'bounded picker layout')
  $('#shareSearch').value = 'group'
  $('#shareSearch').dispatchEvent(new Event('input',{bubbles:true}))
  check(all('.share-option').length === 1, 'filter conversation titles')
  $('.share-option input').click()
  window.__bridgeHandleBack()
  check(!shareButton.dataset.ids && $('#saveAccessBtn').disabled && $('#accessScrim.open'), 'back cancels only picker')
  await openSharePicker(shareButton)
  $('.share-option input').click()
  $('#shareDone').click()
  check(shareButton.dataset.ids === grant && !$('#saveAccessBtn').disabled && !requests.includes('set_agent_policy'),
    'selected group stays a draft without granting the contact with the same ID')
  await openSharePicker(shareButton)
  $('#clearShared').click()
  check(!$('.share-option input:checked'), 'revoke all conversations')
  window.__bridgeHandleBack()
  let reply
  callRpc = () => new Promise(resolve => { reply = resolve })
  const pendingPicker = openSharePicker(shareButton)
  window.__bridgeHandleBack()
  reply({ok:true, data:{threads:[]}})
  await pendingPicker
  check(!$('#sharePicker').children.length && shareButton.dataset.ids === grant, 'ignore late replies after picker closes')
  callRpc = originalRpc
  $('.agent-policy .approval-mode[value=allowed_apps]').click()
  check($('.agent-policy .limited').checked && $('.agent-policy .limited').disabled, 'limited mode forces an allowlist')
  const apps = $('.agent-policy textarea')
  apps.value = ''
  apps.dispatchEvent(new Event('input', {bubbles:true}))
  $('#saveAccessBtn').click()
  check($('#saveAccessBtn').disabled && !$('#confirmSheetScrim.open'), 'empty automatic approval rejected')
  apps.value = 'org.example.chat\norg.example.edited'
  apps.dispatchEvent(new Event('input', {bubbles:true}))
  await loadAgents(true)
  check($('.agent-policy textarea').value.includes('edited'), 'retain draft during live refresh')
  $('#saveAccessBtn').click()
  check($('#confirmSheetScrim.open') && $('#confirmDesc').textContent.includes('org.example.chat'), 'policy consent')
  drag($('#confirmDesc'), 5, 160)
  check($('#accessScrim.open') && !$('#confirmSheetScrim.open') && !pendingConfirmFn &&
    scrollLocked() && apps.value.includes('edited') &&
    !requests.includes('set_agent_policy'), 'pull cancels only top confirmation, preserving draft and scroll lock')
  $('#saveAccessBtn').click()
  window.__bridgeHandleBack()
  check($('#accessScrim.open') && !$('#confirmSheetScrim.open'), 'back preserves editor draft')
  $('.agent-policy .approval-mode[value=phone]').click()
  $('#saveAccessBtn').click()
  let saved
  callRpc = async (method, query) => {
    if (method === 'set_agent_policy') saved = query
    return {ok:true, data:{managed:true, phone_approval:true, operations:queue, agents:[],pending:[]}}
  }
  await runConfirmAction()
  check(saved?.policy.shared_threads?.join() === grant && saved.policy.approval === 'phone' && saved.policy.auto_renew && saved.policy.packages.length === 2 &&
    saved.sha384 === 'cd'.repeat(48) && saved.policy_revision==='32' && !$('#accessScrim.open') && !scrollLocked(),
    'new mode committed to the displayed identity, other settings preserved')
  {
    const profile = {...agent,policy:{approval:'phone',packages:['org.example.chat']}}
    const setup = {...inventory,split_permissions:true,conversation_sharing:true,message_subscriptions:true,
      resolved_groups:true,agents:[profile],operations:queue}
    const next = () => $('.agent-policy .share-entry:not([data-ids])')
    async function selectChat() {
      renderAgents(setup)
      openAccessSheet(0)
      callRpc = fetchOptions
      await openSharePicker($('.agent-policy [data-ids]'))
      $('.share-option input').click()
      $('#shareDone').click()
      check(!next().disabled && next().textContent.includes('Save changes and continue'),
        'a draft selection still gives a path to subscriptions')
    }
    await selectChat()
    const draft = () => policyDraft($('.agent-policy'))
    check(!draft().acknowledge && !$('.acknowledge').disabled, 'new chat sharing is read-only by default')
    $('.display-access[value=off]').click()
    check(draft().display_access==='off' && draft().approval==='read_only' &&
      $('.action-approval.hidden'), 'messages without display or progress access')
    $('.acknowledge').click()
    check(draft().acknowledge && draft().approval==='phone' && draft().display_access==='off',
      'progress confirmation never enables a display')
    $('.display-access[value=view]').click()
    check(draft().acknowledge && draft().display_access==='view','progress and viewing are independent')
    $('.display-access[value=off]').click()
    const calls = []
    let saveOk = false
    callRpc = async (method,q) => {
      calls.push(method)
      check(q.sha384 === profile.sha384, 'continuation is scoped to the displayed agent')
      if (method === 'set_agent_policy') {
        check(q.policy.shared_threads.join() === grant && q.policy.display_access==='off' &&
          q.policy.acknowledge && q.policy.approval==='phone','confirm only progress for the selected chat')
        return saveOk ? {ok:true,data:{...setup,agents:[{...profile,policy:q.policy}]}} :
          {ok:false,error:'PHONE_LOCKED'}
      }
      check(q.op === 'list','continuation must not automatically enable a subscription')
      return {ok:true,data:{subscriptions:[],available:[],limit:8}}
    }
    next().click()
    check($('#confirmSheetScrim.open') && $('#confirmDesc').textContent.includes('open Subscriptions') &&
      !calls.length,'show the grant confirmation first')
    closeConfirm()
    check(!calls.length && !subscriptionPage && $('.agent-policy [data-ids]').dataset.ids === grant,
      'cancel keeps the draft without sharing or querying')
    next().click()
    await runConfirmAction()
    check(!subscriptionPage && !next().disabled && !$('#saveAccessBtn').disabled &&
      calls.join() === 'set_agent_policy', 'failed approval keeps the draft')
    saveOk = true
    next().click()
    await runConfirmAction()
    check(subscriptionPage && $('#accessScrim.open') && !$('#subscriptionPanel.hidden') &&
      calls.join() === 'set_agent_policy,set_agent_policy,manage_subscriptions',
      'successful grant continues on the same sheet')
    window.__bridgeHandleBack()
    check($('#saveAccessBtn').disabled && $('.agent-policy [data-ids]').dataset.ids === grant,
      'back returns to the policy confirmed by the daemon')
    closeAccessSheet()
    await selectChat()
    let finish
    callRpc = () => new Promise(resolve => { finish = resolve })
    next().click()
    const pending = runConfirmAction()
    closeAccessSheet()
    finish({ok:true,data:setup})
    await pending
    check(!subscriptionPage && !$('#accessScrim.open'), 'a late save cannot reopen a dismissed sheet')
  }
  let decision
  callRpc = async (method, query) => {
    if (method === 'decide_operation') decision = query
    return {ok:true, data:{operations:[]}}
  }
  window.__bridgeRefresh = () => {}
  await decideOperation($('#operationList .btn-primary'),true)
  check(decision.allow && decision.request === queue[0].request && decision.sha384 === queue[0].sha384 &&
    !$('#operationList .approval-request'), 'approval bound to exact request and leaf')
  const timed = {...queue[0],duration_options:[...[10,30,60,120,240,480].map(minutes=>({minutes})), 'until_disconnect']}
  const appRequest = {...timed,operation:{kind:'app_access',package:'org.test.timer',reason:'<img src=x> test',
    actions:['launch','tap','submit','destroy']}}
  renderOperations([appRequest])
  const optionalTap=$('.app-request [value=tap]')
  check(optionalTap && !$('.app-request img') && $('.app-request').textContent.includes('<img src=x>') &&
    $('.app-request').textContent.includes('org.test.timer'),'temporary app request displays purpose as text')
  optionalTap.click()
  renderOperations([{...appRequest,seconds:40}])
  check(!optionalTap.checked && $('.app-request [value=submit]').disabled,'countdown preserves narrowed actions')
  await decideOperation($('#operationList .btn-primary'),true)
  check(decision.allow && decision.duration.minutes===10 && decision.actions.join(',')==='launch,destroy',
    'Manager sends only selected actions on this temporary request')
  renderOperations([appRequest])
  await decideOperation($('#operationList .btn-tonal'),false)
  check(!decision.allow && !decision.actions && !decision.duration,'denial grants no capability')
  const pendingPeer = {...timed,request:'ca'.repeat(32)}
  renderOperations([pendingPeer, timed])
  durationRequest = timed.request
  updateRequestCount()
  openUtility('requestsScrim')
  check(all('#operationList .approval-request:not(.hidden)').length === 1 &&
    $('#operationList .approval-request:not(.hidden)').dataset.request === timed.request &&
    $('#requestCount').textContent === '2', 'duration shortcut targets this request only')
  renderOperations([pendingPeer])
  check(!$('#operationList .approval-request:not(.hidden)') && $('#noRequests:not(.hidden)'),
    'expired notification never redirects to another grant')
  window.__bridgeHandleBack()
  check($('#operationList .approval-request:not(.hidden)') && !durationRequest, 'normal review restored on close')
  renderOperations([timed])
  openUtility('requestsScrim')
  const slider = $('#operationList .grant-slider')
  check(slider && slider.value === '0' && slider.max === '6' && slider.step === '1' &&
    slider.getAttribute('aria-valuetext').includes('10'), 'duration defaults to ten minutes')
  const cardHeight = $('#operationList .approval-request').offsetHeight
  const controlsTop = $('#operationList .btn-row').offsetTop
  for (let i=0; i<=6; i++) {
    slider.value = i
    slider.dispatchEvent(new Event('input',{bubbles:true}))
    check(slider.getAttribute('aria-valuetext') === $('#operationList output').textContent &&
        $('#operationList .approval-request').offsetHeight === cardHeight &&
        $('#operationList .btn-row').offsetTop === controlsTop &&
        $('#operationList .grant-head').scrollWidth <= $('#operationList .grant-head').clientWidth,
        'stable discrete duration control at step ' + i)
  }
  check($('#operationList output').textContent === 'Until disconnect', 'final step is connection only')
  const other = {...timed,request:'ce'.repeat(32),operation:{kind:'viewer'}}
  renderOperations([other, {...timed,seconds:44}])
  check(all('.grant-slider')[1] === slider && slider.value === '6' && all('.grant-slider')[0].value === '0',
    'same card preserves the gesture while another connection starts at ten')
  await decideOperation(all('#operationList .btn-primary')[1],true)
  check(decision.source === 'manager' && decision.duration === 'until_disconnect' && decision.request === timed.request,
    'approve only this MCP session until disconnect')
  renderOperations([other])
  $('#operationList .grant-slider').value = 1
  await decideOperation($('#operationList .btn-primary'),true)
  check(decision.request === other.request && decision.duration.minutes === 30,'viewer duration is independent')
  renderOperations([timed])
  $('#operationList .grant-slider').value = 6
  await decideOperation($('#operationList .btn-tonal'),false)
  check(!decision.allow && !('duration' in decision), 'denial carries no duration')
  window.__bridgeHandleBack()
  let ended
  callRpc = async (method, query) => { if (method === 'end_temporary_grants') ended = query; return {ok:true} }
  renderAgents({...inventory,split_permissions:true,conversation_sharing:true,message_subscriptions:true,agents:[{...agent,temporary_grants:{mcp:1,viewer:1,max_seconds:null}}]})
  openAccessSheet(0)
  check($('.temporary-access').textContent.includes('Until disconnect') && $('.temporary-access').textContent.includes('Viewer'),
    'show live access in addition to configured policy')
  $('.agent-policy .display-access[value=view]').click()
  $('.temporary-access button').click()
  check(!ended && $('#confirmSheetScrim.open'), 'confirm before ending access')
  await runConfirmAction()
  check(ended?.sha384 === agent.sha384 && !$('.temporary-access button') &&
    $('.agent-policy .display-access[value=view]').checked && !$('#saveAccessBtn').disabled,
    'end temporary controls on the selected identity without saving policy changes')
  window.__bridgeHandleBack()
  callRpc = async (method, query) => {
    if (method === 'decide_operation') decision = query
    return {ok:true, data:{operations:[]}}
  }
  queue[0].operation = {kind:'swipe',display_id:1,package:'<img src=x>',points:5,duration_ms:1650,hold_ms:320}
  renderOperations([{...queue[0],duration_options:timed.duration_options}])
  const gestureText = $('#operationList .rule-summary').textContent
  check(!$('#operationList img,.grant-slider') && gestureText.includes('1650 ms') && gestureText.includes('320 ms') &&
    gestureText.includes('5 ') && !$('#operationList .btn-primary').textContent.includes('10'),
    'continuous gesture shows point count, duration and hold for one-time approval')
  queue[0].operation = {kind:'tap',display_id:1,package:'<img src=x>',x:10,y:20}
  renderOperations(queue)
  check(!$('#operationList img') && !$('#operationList .btn-primary').textContent.includes('10'),
    'sensitive request requires separate one-time approval')
  await decideOperation($('#operationList .btn-tonal'),false)
  check(!decision.allow && !$('#operationList .approval-request'), 'phone denial')
  callRpc = async method => method === 'get_status'
    ? {ok:true,data:{pending_operations:queue,unread_events:0}}
    : {ok:true,data:{...inventory,operations:queue}}
  meta.approval_alerts = false
  const remoteHeader = trackHeader('#remoteTabs')
  window.__reviewOperations()
  await refreshAll()
  check($('#view-agents.active') && $('#requestsScrim.open .approval-request') &&
    $('#requestCount').textContent === '1' && !$('#operationBanner.hidden'), 'notification opens pending requests')
  remoteHeader('behind pending requests')
  check($('#remoteTabs').getBoundingClientRect().bottom <= top('.approval-links') &&
    scrollLocked(), 'requests stay below tabs while locked')
  check(!$('#enableApprovals.hidden') && $('#requestsScrim.open .approval-request .btn-primary:not(:disabled)'),
    'disabled notifications still allow review inside Manager')
  meta.approval_alerts = true
  await refreshAll()
  check($('#enableApprovals.hidden'), 'hide settings shortcut when alerts return')
  drag($('#requestsHeading'), 0, 175)
  remoteHeader('after dismissing pending requests')
  check(!$('.sheet-scrim.open') && !decision.allow && $('#operationBanner:not(.hidden)'),
    'dismissing review sheet leaves approval pending')
  renderOperations([])
  check($('#operationBanner.hidden') && $('#requestCount').textContent === '0', 'dismiss badge after last request')
  renderAgents(inventory)
  check($('#historyLink.hidden'), 'older service does not advertise approval history')
  check($('#subscriptionLink.hidden'), 'older service has no subscription overview')
  {
    const peers = ['first','second','third'].map((name,index) => ({
      name, sha384:String(index+1).repeat(96), policy:{shared_threads:[grant],approval:index?'read_only':'phone'}
    }))
    const report = {...inventory,conversation_sharing:true,message_subscriptions:true,
      approval_history:true,agents:peers}
    renderAgents(report)
    check(!$('#subscriptionLink.hidden') && $('#subscriptionLink').offsetWidth > 0, 'overview link')
    const pin = peers[1].sha384
    callRpc = async (method,q) => {
      check(method==='manage_subscriptions' && q.op==='list', 'overview can only list subscriptions')
      if (q.sha384===peers[2].sha384) return {ok:false,error:'PKI_BUSY'}
      return {ok:true,data:{available:[{title:'hidden fixture title',conversation_id:grant}],limit:8,
        subscriptions:[{...example,subscription:'<img src=x>',pending:q.sha384===pin?19:3,
          paused:q.sha384===pin,last_ack_ms:q.sha384===pin?Date.now():null}]}}
    }
    await showSubscriptionOverview()
    const overview = $('#subscriptionRows')
    const buttons = all('#subscriptionRows button')
    check(buttons.length===3 && buttons[0].textContent.includes('3 pending') &&
      buttons[1].textContent.includes('Paused · 19 pending') && buttons[1].textContent.includes('Last confirmed') &&
      buttons[2].disabled && !$('#subscriptionRows img') && !overview.textContent.includes('hidden fixture title'),
      'per-agent counts, paused backlog, last ack and isolated failures')
    check(overview.scrollWidth===overview.clientWidth && scrollLocked(), 'overview stays within the sheet')
    buttons[1].click()
    await Promise.resolve()
    check(subscriptionPage?.pin===pin && !$('#subscriptionScrim.open'), 'open subscriptions for the exact agent')
    window.__bridgeHandleBack()
    await Promise.resolve()
    check($('#subscriptionScrim.open') && !$('#accessScrim.open'), 'back from detail restores overview')
    window.__bridgeHandleBack()
    let finish
    callRpc=()=>new Promise(resolve=>{finish=resolve})
    const late=showSubscriptionOverview()
    window.__bridgeHandleBack()
    finish({ok:true,data:{subscriptions:[example]}})
    await late
    check(!overview.childNodes.length && !$('#subscriptionScrim.open'), 'late replies stay dismissed')
  }
  renderAgents({...inventory,approval_history:true})
  check($('.approval-links').scrollWidth <= $('.approval-links').clientWidth &&
    $('#historyLink').offsetWidth > 0, 'history and requests both fit')
  callRpc = async () => ({ok:true, data:{...inventory,approval_history:true}})
  const requestsTop = top('.approval-links')
  $('.review-link').click()
  await Promise.resolve()
  remoteHeader('behind an empty requests sheet')
  check($('#requestsScrim.open #noRequests:not(.hidden)') && top('.approval-links') === requestsTop &&
    $('#remoteTabs').getBoundingClientRect().bottom <= requestsTop, 'empty requests leave both links visible')
  window.__bridgeHandleBack()
  remoteHeader('after closing empty requests')
  const entries = ['allowed','denied','timed_out','cancelled'].map((outcome,i) => ({
    name:'<img src=x>', outcome, at_ms:Date.now(),fingerprint:'ed'.repeat(6),
    action:{kind:['session','viewer','tap','input'][i],tool:'handoff'}
  }))
  entries[0].duration = 'until_disconnect'
  entries[0].source = 'notification'
  entries[0].lifetime = 'ended_by_owner'
  let cleared = false
  callRpc = async method => {
    if (method === 'clear_approval_history') cleared = true
    return {ok:true,data:{entries:cleared ? [] : entries}}
  }
  await showHistory()
  remoteHeader('behind history')
  check($('#historyScrim.open') && all('.history-entry').length === 4 && !$('#historyRows img') &&
    $('#historyRows').textContent.includes('Manual display control') && $('#historyRows').textContent.includes('MCP · Display handoff · Until disconnect'),
    'phone decisions have separate labels and escaped content')
  check($('#historyRows').textContent.includes('Notification · Ended by owner') &&
    $('#historyRows').textContent.includes('Unknown source'), 'source and end reason do not guess older decisions')
  entries[0].action.tool = 'ack_shared_messages'
  await loadApprovalHistory(false)
  check($('#historyRows').textContent.includes('MCP · Confirm subscription progress · Until disconnect'),
    'subscription confirmations keep their session duration in history')
  $('#clearHistory').click()
  remoteHeader('behind the nested confirmation')
  window.__bridgeHandleBack()
  check(!cleared && $('#historyScrim.open') && $('#historyRows .allowed'), 'cancel keeps history')
  $('#clearHistory').click()
  await runConfirmAction()
  check(cleared && $('#clearHistory').disabled && !$('.history-entry'), 'confirmed history clear')
  window.__bridgeHandleBack()
  callRpc = async () => ({ok:false,error:'PHONE_LOCKED'})
  await showHistory()
  check($('#historyRows').textContent === tr('agent_locked') && $('#clearHistory').disabled, 'locked history')
  window.__bridgeHandleBack()
  callRpc = async () => ({ok:true,data:{entries}})
  const opening = showHistory()
  drag($('#historyTitle'), 0, 220)
  await opening
  await finishDismissal('#historyScrim')
  check(!$('#historyScrim.open') && !$('#historyRows').textContent, 'ignore late history after dismissal')
  {
    const def={id:'def-a',revision:'r1',title:'<img src=x> Work / a rather long list',threads:[grant]}
    const sharedAgent={...agent,online:true,policy:{approval:'phone',display_access:'control',acknowledge:true,shared_threads:[grant]}}
    const info={...inventory,agents:[sharedAgent],subscription_catalog:true,conversation_sharing:true,
      message_subscriptions:true,split_permissions:true,resolved_groups:true}
    const bound={...example,definition_id:def.id,sha384:agent.sha384,agent:agent.name,gap:true}
    const data={definitions:[def],bindings:[bound],limit:128}
    const commands=[]
    const sample={id:9,package:'org.example.chat',app_label:'Synthetic',title:'<img src=x> Lab',source:'notification',is_group:true}
    const other='c_'+'b'.repeat(32)
    const mock=async (method,q)=>{
      if(method==='get_status') return {ok:true,data:{capture_connected:true}}
      if(method==='list_agents') return {ok:true,data:info}
      if(method==='list_inbox') return {ok:true,data:{threads:q.is_group===false?
        [{thread_id:other.slice(2),latest:{...sample,title:'Other',is_group:false}}]:
        [{thread_id:grant.slice(2),latest:sample}],has_more:false}}
      if(method!=='manage_subscriptions') return {ok:false}
      if(q.op==='catalog') return {ok:true,data}
      if(q.op!=='list') commands.push(q)
      return {ok:true,data:{definitions:[def],subscriptions:[bound],limit:8,can_rename:true,
        available:[{conversation_id:grant,title:sample.title,package:sample.package}]}}
    }
    callRpc=mock
    renderAgents(info)
    selectView('messages')
    await loadMessages()
    renderConversationList([{key:grant.slice(2),sourceId:grant,pinned:false,title:'Synthetic',appLabel:'Lab',
      latestTs:Date.now(),latestMsg:{body:'body'},count:1,unread:1}],0)
    const wrapper=$('.conv-swipe')
    checkCover(wrapper)
    drag($('.conv-row'),-165)
    wrapper.getBoundingClientRect()
    wrapper.getAnimations({subtree:true}).forEach(a=>a.finish())
    check(wrapper.dataset.side==='delete' && getComputedStyle($('.conv-action.subscribe')).opacity==='1' &&
      Math.abs($('.conv-row').getBoundingClientRect().right-$('.subscribe').getBoundingClientRect().left)<1,
      'swipe reveals both subscription and delete buttons')
    await subscribeFromChat(grant)
    check($('#definitionScrim.open') && !$('#definitionRows img') && $('#definitionRows .catalog-item').disabled,
      'no removing the only source, escape list names')
    window.__bridgeHandleBack()
    checkCover(wrapper)
    drag($('#inboxTabs'),-190)
    await loadCatalog()
    finishPaging?.()
    check(currentView==='subscriptions' && !$('#navDrawer.open') && $('#subscriptionLink.hidden') &&
      !$('#catalogRows img') && $('#catalogRows .pending-badge')?.getAttribute('aria-label')==='3 pending' &&
      $('#catalogRows').textContent.includes('Gap') && $('#inboxTools.hidden'),'subscriptions in inbox')
    check(Array.from(all('#inboxTabs button')).every(b=>b.scrollWidth<=b.clientWidth && b.getBoundingClientRect().right<=width) &&
      $('#view-subscriptions').scrollWidth <= $('#view-subscriptions').clientWidth,'narrow catalog fits')
    check($('[data-i18n="by_agent"]').textContent==='By identity' &&
      ['by_source','by_agent'].every(key=>{
        const tab=$('[data-i18n="'+key+'"]')
        return tab.scrollWidth<=tab.clientWidth && tab.getBoundingClientRect().right<=width
      }),'list and identity groupings fit without clipping')
    check($('#catalogRows .catalog-heading strong').textContent===def.title &&
      $('#catalogRows .binding-rows strong').textContent===bound.subscription &&
      $('#catalogRows .binding-peer').textContent===agent.name &&
      !$('#catalogRows .catalog-heading .pending-badge') &&
      $('#catalogRows .binding-bar').getBoundingClientRect().bottom<=
        $('#catalogRows .binding-rows').getBoundingClientRect().top+1,'separate subscription sources and binding progress')
    drag($('#catalogRows .catalog-heading'),-180,0,220,'touchcancel')
    finishPaging?.()
    check(!byAgent && all('.catalog-pane').length===1,'cancelled grouping drag keeps one pane')
    drag($('#catalogRows .catalog-heading'),-180,2,220)
    finishPaging?.()
    check(byAgent && currentView==='subscriptions' && !$('#navDrawer.open') &&
      all('.catalog-pane').length===1,'swipe to Agent grouping before rules')
    check($('#catalogRows .catalog-heading').textContent.includes(agent.name) &&
      $('#catalogRows .binding-peer').textContent===def.title && !$('#catalogRows img'),'group bindings by Agent')
    drag($('#view-subscriptions'),-174)
    finishPaging?.()
    check(currentView==='rules','last grouping leads to rules')
    drag($('#view-rules'),174)
    finishPaging?.()
    await loadCatalog()
    check(byAgent && currentView==='subscriptions','return from rules to adjacent grouping')
    drag($('#catalogRows'),174)
    finishPaging?.()
    check(!byAgent && currentView==='subscriptions','swipe back to subscriptions before messages')
    drag($('#catalogRows'),174)
    finishPaging?.()
    check(currentView==='messages' && !$('#navDrawer.open'),'first grouping leads to messages')
    drag($('#view-messages'),-175)
    finishPaging?.()
    await loadCatalog()
    check(!byAgent && currentView==='subscriptions','return from messages to subscription grouping')
    groupCatalog(true)
    check($('#catalogRows .bind-subscription') && $('#agentList .bind-subscription'),'both Agent entries offer binding')
    $('#catalogRows .bind-subscription').click()
    await new Promise(r=>setTimeout(r,0))
    check(subscriptionPage?.form?.picking && $('.subscription-choice strong').textContent===def.title &&
      !$('.subscription-options img') && !$('#saveAccessBtn').offsetHeight && $('#saveAccessBtn').disabled &&
      !$('#subscriptionPanel').textContent.includes('New subscription') &&
      $('#subscriptionPanel').scrollWidth===$('#subscriptionPanel').clientWidth,'choose existing subscriptions directly')
    $('.subscription-choice').click()
    check(subscriptionPage?.form?.def===def,'select listed subscription')
    window.__bridgeHandleBack()
    check(subscriptionPage?.form?.picking,'back to direct picker')
    window.__bridgeHandleBack()
    await loadCatalog()
    check(!subscriptionPage && !$('#accessScrim.open') && byAgent,'back to agent grouping')
    selectView('agents')
    await loadAgents()
    const quickBind=$('#agentList .bind-subscription')
    check(quickBind.querySelector('.glyph').getBoundingClientRect().width>0 &&
      $('#agentList').scrollWidth===$('#agentList').clientWidth,'Remote shortcut is visible on narrow screens')
    quickBind.click()
    await new Promise(r=>setTimeout(r,0))
    check(subscriptionPage?.form?.picking && subscriptionPage.pin===agent.sha384,'Remote opens the picker in one tap')
    const originalTitle=def.title
    def.title='手机上的私人订阅'
    $('.subscription-choice').click()
    check($('#subscriptionName').value!==def.title,'a private list title is never copied to a binding')
    def.title=originalTitle
    window.__bridgeHandleBack()
    const dismissPicker=close=>{
      const sheet=$('#accessScrim .sheet')
      sheet.getAnimations().forEach(a=>a.finish())
      const before=sheet.offsetHeight
      close()
      check(currentView==='agents' && !subscriptionPage && !$('#accessScrim.open'),'return to Remote after quick bind')
      check(sheet.offsetHeight===before && !$('#agentEditor').offsetHeight,
        'keep the picker mounted throughout dismissal '+before+' -> '+sheet.offsetHeight)
    }
    dismissPicker(()=>window.__bridgeHandleBack())
    for (const close of [
        ()=>$('#accessScrim .access-heading button').click(),
        ()=>$('#accessScrim').click(),
        ()=>drag($('#accessTitle'),0,220)]) {
      await catalogAgent(agent.sha384,{pick:true})
      check(subscriptionPage?.form?.picking && $('.subscription-choice'),'reopen direct picker during dismissal')
      dismissPicker(close)
    }
    openAccessSheet(0)
    await Promise.resolve()
    check($('#subscriptionPanel.hidden') && $('#agentEditor').offsetHeight && $('#accessScrim.open'),
      'an old exit callback cannot clear a reopened editor')
    closeAccessSheet()
    {
      let totals=0
      let connected={...sharedAgent,connections:{readonly:2,act:1}}
      callRpc=async(method,q)=>{
        if(method==='list_agents') return {ok:true,data:{...info,binding_counts:true,agents:[connected]}}
        if(method==='manage_subscriptions' && q.op==='binding_counts'){
          totals++
          return {ok:true,data:{[agent.sha384]:1}}
        }
        return mock(method,q)
      }
      await loadAgents()
      await loadAgents(true)
      const summary=$('#agentList .identity-name + .access-sub')
      check(totals===1 && summary.textContent.includes('3 sessions') && summary.textContent.includes('1 binding') &&
        $('#agentNav').textContent==='Identities' && $('#agentList').scrollWidth<=$('#agentList').clientWidth,
        'connection totals separate from bindings without polling the ledger')
      $('#agentList .agent-line').click()
      check(Array.from(all('.identity-metrics strong'),el=>el.textContent.trim()).join()==='2,1,1' &&
        !$('.identity-certificate').open,'per-role connections and binding count above permissions')
      $('.identity-certificate').open=true
      check($('.identity-certificate code').textContent.replace(/\s/g,'')===agent.sha384 &&
        $('#agentEditor').scrollWidth<=$('#agentEditor').clientWidth,'certificate fits the identity editor')
      await openSubscriptions($('.binding-stat'))
      check(subscriptionPage?.pin===agent.sha384 && $('.subscription-row'),'open this identity’s bindings from its count')
      leaveSubscriptions()
      window.__bridgeHandleBack()
      connected={...connected,sha384:'a3'.repeat(48)}
      await loadAgents(true)
      check(totals===2 && !$('#agentList .binding-summary').textContent,
        'a new pin with the same name cannot inherit the previous binding count')
      callRpc=mock
    }
    selectView('subscriptions')
    await loadCatalog()
    // A different owner action can revoke a pairing without changing any
    // subscriptions. Names are reusable, so compare the actual Act pins.
    const temporary={...sharedAgent,name:'temporary',sha384:'a4'.repeat(48)}
    const temporaryRow=()=>$('#catalogRows [data-pin="'+temporary.sha384+'"]')
    renderAgents({...info,agents:[sharedAgent,temporary]})
    renderCatalog()
    check(temporaryRow(),'unbound agent initially shown')
    await loadCatalog()
    check(!temporaryRow(),'manual catalog refresh removes a revoked agent')
    let finishRoster
    callRpc=(method,q)=>method==='list_agents'
      ? new Promise(resolve=>{finishRoster=resolve}) : mock(method,q)
    const slow=loadCatalog()
    callRpc=mock
    await loadCatalog()
    finishRoster({ok:true,data:{...info,agents:[sharedAgent,temporary]}})
    await slow
    check(!temporaryRow(),'late inventory cannot restore revoked agents')
    info.agents=[sharedAgent,temporary]
    await loadAgents(true)
    check(temporaryRow(),'pairing added while viewing the catalog')
    info.agents=[sharedAgent,{...temporary,sha384:'ab'.repeat(48)}]
    await loadAgents(true)
    check(!temporaryRow() && $('#catalogRows [data-pin="'+'ab'.repeat(48)+'"]'),'same name re-paired with a fresh pin')
    info.agents=[sharedAgent]
    await loadAgents(true)
    check(!$('#catalogRows').textContent.includes(temporary.name),'external revocation without leaving subscriptions')
    groupCatalog(false)
    chooseSubscriber(0)
    check(!$('#definitionRows').textContent.includes(temporary.name),'revoked identity absent from binding picker')
    window.__bridgeHandleBack()
    let attempts=0
    callRpc=async(method,q)=>{
      const res=await mock(method,q)
      if(method==='manage_subscriptions' && q.op==='list') {
        if (++attempts===1) return {ok:false}
        res.data.definitions=[]
      }
      return res
    }
    await catalogAgent(agent.sha384,{pick:true})
    await commitAccessSheet()
    check(attempts===2 && $('#subscriptionPanel .empty-state') && !$('#saveAccessBtn').offsetHeight &&
      !$('#subscriptionPanel button') && !$('#definitionScrim.open'), 'empty binding picker offers no creation shortcut')
    await commitAccessSheet()
    check(subscriptionPage.form?.picking && !$('#subscriptionName') && !commands.length,'empty picker cannot submit a subscription')
    await leaveSubscriptions()
    callRpc=mock
    def.threads.push(removed)
    await editDefinition(0)
    check($('#definitionOptions .missing-chats') && $('#definitionSave').textContent.includes('1 chat') &&
      !$('#definitionOptions').textContent.includes(removed.slice(-8)) && definitionDraft.selected.has(removed),
      'absent sources stay separate and do not inflate the selection count')
    $('#definitionOptions .missing-chats button').click()
    saveDefinition()
    check($('#confirmSheetScrim.open') && !definitionDraft.selected.has(removed) && !commands.length,
      'removing an unavailable source still discloses binding impact')
    closeConfirm()
    window.__bridgeHandleBack()
    def.threads.pop()
    const header=trackHeader('#inboxTabs')
    await editDefinition(0)
    header('while editing subscription')
    check($('#definitionOptions .share-option') && !$('#definitionOptions img') &&
        $('#definitionOptions').textContent.includes('Lab'),'escape subscription source labels')
    $('#definitionSearch').value='Other'
    renderSources()
    $('#definitionOptions input').click()
    saveDefinition()
    check(!commands.length && $('#confirmDesc').textContent.includes(agent.name+' / default'),'preview binding impact')
    await runConfirmAction()
    check(commands[0].op==='edit_definition' && commands[0].revision==='r1' && commands[0].threads.includes(grant) &&
      commands[0].threads.includes(other) && !commands[0].sha384,'editing sources cannot write a policy')
    await editDefinition()
    $('#definitionName').value='Fixture'
    $('#definitionOptions input').click()
    await saveDefinition()
    check(commands[1].op==='define' && !commands[1].sha384,'independent definition')
    chooseSubscriber(0)
    await catalogAgent(agent.sha384,{def})
    check(subscriptionPage?.form?.def===def && $('#subscriptionPanel .binding-chats li') &&
      !$('#subscriptionPanel input[type=checkbox]') &&
      $('.binding-context .source-label').textContent===def.title && !$('.binding-context img') &&
      $('.binding-context span:last-child').textContent===agent.name &&
      $('#subscriptionPanel').scrollWidth === $('#subscriptionPanel').clientWidth,'binding reviews exact source selection')
    check(validBindingName('𠮷'.repeat(32)) && validBindingName('简繁體_第2組') &&
      !validBindingName('中'.repeat(33)) && !validBindingName('-日报') && !validBindingName('群/聊'),
      'binding names count Unicode code points and reject separators')
    $('#subscriptionName').value='群聊_週報-2'
    await saveSubscription()
    check(commands[2].op==='bind' && commands[2].sha384===agent.sha384 && commands[2].name==='群聊_週報-2' &&
      commands[2].definition_id===def.id && commands[2].revision===def.revision && commands[2].start==='now',
      'explicit binding, exact pin and version, no silent history')
    await leaveSubscriptions()
    check(!$('.sheet-scrim.open') && currentView==='subscriptions','return to list')
    await editDefinition(0)
    deleteDefinition()
    check($('#confirmDesc').textContent.includes('default'),'deletion lists affected clients')
    closeConfirm()
    window.__bridgeHandleBack()
    check(commands.length===3,'cancelled removal has no side effects')
    def.threads.push(other)
    // An unrelated grant, a missing source and an app restriction must not leak into a bulk grant.
    const restricted='c_'+'7'.repeat(32),outside='c_'+'8'.repeat(32)
    const guarded={...sharedAgent,policy:{...sharedAgent.policy,packages:[sample.package],shared_threads:[grant,outside,removed]}}
    info.agents=[guarded]
    renderAgents(info)
    def.threads.push(restricted,removed)
    callRpc=async(method,q)=>{
      const res=await mock(method,q)
      if(method==='list_inbox' && !q.is_group) for(const id of [restricted,outside])
        res.data.threads.push({thread_id:id.slice(2),latest:{...sample,title:id===restricted?'Blocked':'Other list',
          package:id===restricted?'org.other':sample.package,is_group:false}})
      return res
    }
    chooseSubscriber(0)
    await catalogAgent(agent.sha384,{def})
    await reviewBindingAccess()
    check(all('#shareOptions input').length===2 && $('#shareOptions input:disabled').value===restricted &&
      !$('#shareOptions').textContent.includes('Other list') && $('#shareOptions .missing-chats') &&
      !$('#shareOptions .missing-chats button'),'scoped picker cannot change unrelated grants or remove sources')
    $('#selectListed').click()
    check([...sharePicker.selected].join()===other && $('#selectListed').textContent==='Deselect all','bulk choice honors app limits')
    $('#shareSearch').value='Blocked'
    renderShareOptions()
    check($('#selectListed').disabled && sharePicker.selected.has(other), 'filtered-out selection is not a select-all target')
    $('#shareDone').click()
    check(subscriptionPage.form.additions.length===1 && commands.length===3 && !sharePicker,'scoped additions are draft only')
    window.__bridgeHandleBack()
    check($('#definitionScrim.open') && $('#definitionRows .catalog-item') && !$('#accessScrim.open'),
      'list-first back returns to identity choice')
    window.__bridgeHandleBack()
    def.threads.splice(-2)
    callRpc=mock
    info.agents=[sharedAgent]
    renderAgents(info)
    const granted=[]
    callRpc=async (method,q)=>{
      if (method==='set_agent_policy') {
        granted.push(q)
        return {ok:true,data:{...info,agents:[{...sharedAgent,policy_revision:'8',
          policy:{...sharedAgent.policy,shared_threads:[grant,...q.chats.add]}}]}}
      }
      const res=await mock(method,q)
      if (method==='manage_subscriptions' && q.op==='list' && granted.length)
        res.data.available.push({conversation_id:other,title:'Other',package:sample.package})
      return res
    }
    await catalogAgent(agent.sha384,{pick:true})
    $('.subscription-choice').click()
    $('#subscriptionName').value='project'
    $('#subscriptionPanel .sub-start button:last-child').click()
    const draft=subscriptionPage
    const field=$('#subscriptionName')
    const review=$('.review-chats').getBoundingClientRect()
    const measure=field.getBoundingClientRect()
    check(Math.abs(review.left-measure.left)<1 && Math.abs(review.right-measure.right)<1 &&
      review.height>=44,'review button aligns with binding form')
    await reviewBindingAccess()
    check(all('#shareOptions input').length===1 && $('#shareOptions input').value===other &&
      !$('#shareOptions input:checked') && !$('#clearShared') && !$('.chat-choices-head img') &&
      $('.chat-choices-head strong').textContent===def.title && !$('#subscriptionPanel.hidden') && $('#accessScrim').inert &&
      $('#sharePicker').scrollWidth===$('#sharePicker').clientWidth, 'scope picker to missing chats in this list')
    const select=$('#selectListed').getBoundingClientRect()
    const title=$('.chat-choices-head strong').getBoundingClientRect()
    check(Math.abs(select.top+select.bottom-title.top-title.bottom)<2 &&
      Math.abs(select.right-$('#shareSearch').getBoundingClientRect().right)<1,'bulk selection aligned with its heading and search field')
    $('#selectListed').click()
    window.__bridgeHandleBack()
    check(subscriptionPage===draft && $('#subscriptionName')===field && !draft.form.additions.length &&
      !$('#subscriptionPanel.hidden') && !$('#agentEditor').offsetHeight,'system back cancels only the picker')
    await reviewBindingAccess()
    drag($('#shareTitle'),0,220)
    check(subscriptionPage===draft && !sharePicker && !$('#subscriptionPanel.hidden'),'drag down only dismisses the picker')
    await reviewBindingAccess()
    $('#selectListed').click()
    $('#shareDone').click()
    check(!granted.length && commands.length===3 && $('#subscriptionName')===field && field.value==='project' &&
      $('#accessTitle').textContent==='New binding' && $('.binding-pending') && !$('#agentEditor').offsetHeight &&
      draft.form.start==='history' && $('#saveAccessBtn').textContent==='Save chat access',
      'use selection returns to the same draft without jumping to permissions or writing access')
    await reviewBindingAccess()
    check($('#shareOptions input:checked')?.value===other,'review restores draft additions')
    $('#selectListed').click()
    $('#shareScrim .access-heading button').click()
    check(draft.form.additions.length===1 && !sharePicker,'close cancels selection without abandoning a prior draft')
    $('#saveAccessBtn').click()
    check($('#confirmSheetScrim.open') && !granted.length && $('#confirmChats').textContent.includes('Other'),
      'review required before sharing')
    closeConfirm()
    check(!granted.length && draft.form.additions.length===1 && !$('#confirmChats').childNodes.length,'cancel preserves pending additions')
    const ownerRpc=callRpc
    for (const error of ['POLICY_CHANGED','SOURCE_UNAVAILABLE','DEFINITION_CHANGED']) {
      let attempts=0
      callRpc=async(method,q)=>{
        if(method!=='set_agent_policy') return ownerRpc(method,q)
        attempts++
        check(q.policy_revision==='7' && q.chats.subscription.revision==='r1','pin the original approval')
        return {ok:false,error}
      }
      $('#saveAccessBtn').click()
      await runConfirmAction()
      check(attempts===1 && !granted.length && !draft.busy && $('#subscriptionName')===field && !$('#saveAccessBtn').disabled &&
        $('#toast').textContent.includes('changed'),'stale approval stops without automatic retry '+error)
    }
    callRpc=async(method,q)=>method==='manage_subscriptions' && q.op==='list' ? {ok:false} : ownerRpc(method,q)
    $('#saveAccessBtn').click()
    await runConfirmAction()
    check(granted.length===1 && $('#subscriptionName')===field && $('#saveAccessBtn').textContent===tr('btn_refresh'),
      'failed refresh after saving keeps the form and offers only a read retry')
    callRpc=ownerRpc
    await commitAccessSheet()
    check(granted.length===1 && granted[0].chats.add.join()===other && !granted[0].chats.remove.length &&
      granted[0].chats.subscription.definition_id===def.id && !granted[0].policy && editingAgent.policy_revision==='8' &&
      granted[0].sha384===agent.sha384 && $('#subscriptionName')===field && field.value==='project' &&
      subscriptionPage.form.start==='history' && commands.length===3 && $('#saveAccessBtn').textContent==='Bind' &&
      !$('.binding-pending') && !$('.review-chats'),'stay in the same binding draft after granting, bind separately')
    await leaveSubscriptions()
    await leaveSubscriptions()
    {
      const q={group_id:'team',title:'Shared <img src=x>',members:['second'],working:['second'],definition_id:def.id,
        pending:4,paused:false,revision:'g1'}
      const member={...sharedAgent,policy_revision:'7',policy:{...sharedAgent.policy,
        acknowledge:false,shared_threads:[],permissions:{apps:{},progress:'deny',bindings:{},viewer:'off',viewer_destroy:false,message_packages:null}}}
      const currentInfo={...info,agents:[member],consumer_groups:true,scoped_permissions:true}
      const writes=[], catalogEdits=[]
      const id='b:'+'1'.repeat(32)
      const joined={...bound,subscription:'default',binding_id:id,members:2,group_id:q.group_id,
        chats:1,member_paused:false,group_paused:false,can_claim:true}
      const snapshot=()=>({definitions:[def],subscriptions:writes.length?[joined]:[],limit:8,available:[],can_rename:true,
        groups:[q],policy_revision:member.policy_revision})
      callRpc=async(method,request)=>{
        if(method==='list_agents')return {ok:true,data:currentInfo}
        if(method==='set_agent_policy')throw new Error('must not create a direct grant')
        if(method==='manage_subscriptions'){
          if(request.op==='catalog')return {ok:true,data:{...data,groups:[q],bindings:writes.length?[joined]:[]}}
          if(request.op==='list')return {ok:true,data:snapshot()}
          if(['create_group','copy_group'].includes(request.op)){
            catalogEdits.push(request)
            return {ok:true}
          }
          if(request.op==='bind'){
            writes.push(request)
            member.policy_revision='8'
            member.policy.shared_threads=[grant]
            member.policy.permissions.bindings[id]='session'
            return {ok:true,data:snapshot()}
          }
        }
        return mock(method,request)
      }
      renderAgents(currentInfo)
      await catalogAgent(agent.sha384,{pick:true})
      check(!$('#agentEditor button.share-entry[data-ids]')&&$('#agentEditor .share-entry.hidden[data-ids]'),
        'no direct chat grant on identities')
      const panel=$('#subscriptionPanel')
      check(panel.textContent.includes(q.title) && !panel.querySelector('img'),'choose existing progress by title')
      await selectBinding(0)
      check($('#saveAccessBtn').disabled && !panel.querySelector('img,[name=queue],.scope-choice,#subscriptionName,.sub-start') &&
        panel.querySelector('#shareOptions') && !$('#shareScrim.open'),
        'join in one step without creation, start position or access settings')
      const atLimit={existing:Array.from({length:64},(_,i)=>String(i)),selected:new Set()}
      check(fitsChatLimit(atLimit,['1'])&&!fitsChatLimit(atLimit,['extra']),
        'reuse one chat across queues without double counting or exceeding the per-identity cap')
      check($('#shareOptions input[value="'+grant+'"]') && !$('#shareOptions input:checked'),'select each exact source')
      $('#shareOptions input[value="'+grant+'"]').click()
      check(!writes.length && !$('#saveAccessBtn').disabled && panel.scrollWidth<=panel.clientWidth+1 &&
        subscriptionPage.form.group.group_id==='team','review the same progress on every width')
      saveSubscription()
      check(!writes.length && $('#confirmDesc').textContent.includes('second') && !$('#confirmChats img'),'confirm impact before joining')
      closeConfirm()
      saveSubscription()
      await runConfirmAction()
      const change=writes[0]
      check(writes.length===1 && change.op==='bind' && change.name==='default' && change.start==='checkpoint' &&
        change.membership.threads.join()===grant && change.membership.group_revision==='g1' &&
        change.membership.group_id==='team' && change.membership.rule==='session' &&
        change.membership.policy_revision==='7' && editingAgent.policy_revision==='8',
        'one versioned operation grants and joins, then reloads access')
      check($('.subscription-row .sub-skip.hidden') && $('#subscriptionPanel').textContent.includes('2 identities'),
        'shared backlog reset is a queue operation')
      check($('.membership-caption')?.textContent.includes(def.title) && $('.membership-caption')?.textContent.includes(q.title),
        'show current memberships under Captured messages on success')
      await leaveSubscriptions()
      openAccessSheet(0)
      await Promise.resolve()
      check($('.membership-caption')?.textContent.includes(q.title) && !$('.membership-caption img'),'show current membership inline after reopening identity')
      await openScopeEditor($('.by-binding'),'bindings')
      check($('.binding-options .scope-choice')?.value==='session' && $('.binding-options').textContent.includes(q.title) &&
        !$('.binding-options img'),'claim scope refers to binding title')
      finishScopeEditor(false)
      await openSubscriptions($('.membership-caption').closest('button'))
      check($('#bindingScrim.open .subscription-row') && $('.subscription-row summary').textContent.includes(q.title),
        'nested identity editor shows existing membership')
      bindingPicker()
      check($('.subscription-choice:disabled .joined-note'),'existing memberships cannot be added twice')
      leaveSubscriptions()
      leaveSubscriptions()
      closeAccessSheet()
      await loadCatalog()
      if(currentView==='subscriptions'){
        setCatalogGroup(false)
        renderCatalog()
        check($('#catalogRows .queue-card')?.textContent.includes('Processing · second') && !$('#catalogRows img'),'owner sees the active processor on one escaped shared queue')
        const row=$('#catalogRows .queue-card')
        check(!row.textContent.includes('default') && row.querySelector('.catalog-item strong').textContent===member.name &&
          getComputedStyle(row.querySelector('.catalog-item')).borderInlineStartWidth==='0px' &&
          row.scrollWidth<=row.clientWidth+1,'identity replaces repeated aliases without stray borders')
        row.querySelector('.queue-controls .btn').click()
        check($('#definitionRows .catalog-item:disabled')?.textContent.includes('Joined'),'already joined disabled in identity picker')
        closeUtility(definitionSheet())
        queueMenu(0)
        manageQueue(0,'copy')
        check($('#definitionName') && !$('#definitionRows .subscription-start') && !$('#definitionSave').disabled,
          'copy binding only asks for a name')
        await saveDefinition()
        const copy=catalogEdits[0]
        check(copy?.op==='copy_group' && copy.definition_id===def.id && copy.revision===def.revision &&
          copy.group_revision===q.revision && copy.group_id===q.group_id && copy.title==='default-copy' &&
          !('start' in copy) && !('membership' in copy),'duplicate commits one versioned snapshot without grants')
        groupForm(0)
        check($('#definitionRows .subscription-start .active')?.textContent==='From now','new progress has an explicit start')
        $('#definitionName').value='日报'
        $('#definitionName').dispatchEvent(new Event('input'))
        $('#definitionRows .subscription-start button:last-child').click()
        await saveDefinition()
        const created=catalogEdits[1]
        check(catalogEdits.length===2 && created?.op==='create_group' && created.definition_id===def.id &&
          created.revision===def.revision && created.title==='日报' && created.start==='history' && !('membership' in created),
          'create progress without joining any identity')
        setCatalogGroup(true)
        check($('#catalogRows .catalog-item')?.textContent.includes(q.title) && !$('#catalogRows img'),
          'the identity tab renders the binding title as plain text')
        setCatalogGroup(false)
        manageQueue(0,'skip')
        check($('#confirmSheetScrim.open') && $('#confirmDesc').textContent.includes('Pending 4'),'queue action preview')
        closeConfirm()
      }
      callRpc=mock
      renderAgents(info)
      await loadCatalog()
    }
    const renameCalls=[]
    const occupied={...bound,subscription:'早报',revision:'s3'}
    let current={...bound,subscription:'晚报',paused:true,unavailable:1}
    callRpc=async (method,q)=>{
      const res=await mock(method,q)
      if (method==='manage_subscriptions' && q.sha384) {
        if (q.op!=='list') {
          renameCalls.push(q)
          current={...current,subscription:q.new_name,revision:'s4'}
        }
        res.data.subscriptions=[occupied,current]
      }
      return res
    }
    await catalogAgent(agent.sha384,{name:'晚报'})
    const renameBtn=()=>$('.subscription-row[open] .sub-rename')
    check(renameBtn()?.offsetHeight>=42 && $('#subscriptionPanel').scrollWidth===$('#subscriptionPanel').clientWidth,
      'rename is available for paused bindings and fits alongside skip')
    renameBtn().click()
    const typeName=value=>{
      $('#subscriptionName').value=value
      $('#subscriptionName').dispatchEvent(new Event('input'))
    }
    check($('#subscriptionName').value==='晚报' && $('#saveAccessBtn').disabled && !$('.sub-start') &&
      !$('#subscriptionPanel img') && $('#renameNote').textContent.includes('default binding'),
      'rename identifies binding, warns about clients and has no reset options')
    for(const invalid of ['早报','bad name','中'.repeat(33)]) {
      typeName(invalid)
      check($('#saveAccessBtn').disabled && $('#renameError').textContent,'block duplicates and malformed names')
      await saveSubscription()
    }
    typeName('取消')
    window.__bridgeHandleBack()
    check(!renameCalls.length && renameBtn() && $('.subscription-row[open] .binding-title').textContent==='晚报',
      'cancel returns to the expanded original binding with no changes')
    renameBtn().click()
    typeName('週末简报_2')
    check(!$('#saveAccessBtn').disabled && !$('#renameError').textContent,'valid Chinese edit')
    await Promise.all([saveSubscription(),saveSubscription()])
    check(renameCalls.length===1 && renameCalls[0].op==='rename' && renameCalls[0].name==='晚报' &&
      renameCalls[0].new_name==='週末简报_2' && renameCalls[0].revision===bound.revision &&
      renameCalls[0].sha384===agent.sha384 && !('threads' in renameCalls[0]) && !('start' in renameCalls[0]) &&
      $('.subscription-row[open] .binding-title').textContent==='週末简报_2','one revision-bound rename reopens the updated binding')
    await leaveSubscriptions()
    callRpc=mock
    drag($('#inboxTabs'),-178)
    check(currentView==='rules','swipe from subscription to rules')
    drag($('#inboxTabs'),178)
    check(currentView==='subscriptions' && !$('#navDrawer.open'),'back to subscription')
    drag($('#inboxTabs'),178)
    check(currentView==='messages' && !$('#navDrawer.open'),'back to inbox before drawer')
    finishPaging?.()
    drag($('#inboxTabs'),178)
    check($('#navDrawer.open'),'only leftmost pane can open drawer')
    closeDrawer()
    // Chat details are a read-only snapshot until one specific change is confirmed.
    await loadMessages()
    const key=grant.slice(2)
    const row={...sharedAgent,active:true,readable:true,conversation_id:grant,ends_ack:true}
    const source={...def,conversation_id:grant,source_count:2,bindings:[
      {name:'daily',identity:agent.name,pending:0},{name:'周报',identity:'other',pending:21,paused:true,gap:true},
      {name:'<img src=x>',identity:'blocked',pending:null}]}
    const details={count:23,through_id:29,grants:[row],sources:[source]}
    const changes=[]
    let stale=true
    const roster={...info,chat_access:true}
    const detailMock=async(method,q)=>{
      if(method==='manage_subscriptions' && q.op==='chat_access') {
        check(q.thread_id===key && !q.sha384,'exact owner thread')
        return {ok:true,data:JSON.parse(JSON.stringify(details))}
      }
      if(method==='list_agents')return {ok:true,data:roster}
      if(method==='set_agent_policy'){
        changes.push(q)
        if(stale){
          stale=false
          row.policy_revision='8'
          return {ok:false,error:'POLICY_CHANGED'}
        }
        details.grants=[]
        return {ok:true,data:roster}
      }
      if(method==='manage_subscriptions' && ['remove_source','delete_definition'].includes(q.op)){
        changes.push(q)
        details.sources=[]
        return {ok:true}
      }
      if(method==='delete_event'){
        changes.push(q)
        return {ok:true,data:{deleted:23}}
      }
      return mock(method,q)
    }
    callRpc=detailMock
    renderAgents(roster)
    activeThreadKey=key
    renderMessagesView(false)
    check(!$('#threadInfo').disabled && !canInspectChat({sourceId:''}),'only captured chats have access details')
    $('#threadInfo').click()
    await Promise.resolve()
    const box=$('#chatRows')
    check($('#chatScrim.open') && $('#chatSummary').textContent.includes('23') &&
      !$('#chatScrim img') && !box.textContent.includes(grant) && !box.textContent.includes(agent.sha384) &&
      box.scrollWidth===box.clientWidth && !changes.length,'safe detail sheet for the selected chat')
    check(all('#chatRows .pending-badge').length===2 && $('#chatRows .pending-badge.done') &&
      box.textContent.includes('21 pending') && box.textContent.includes('No access') &&
      box.textContent.includes('Paused') && box.textContent.includes('History gap'),'per-chat binding progress and unavailable grants')
    const height=box.offsetHeight
    $('#chatDelete').click()
    check($('#confirmDesc').textContent.includes('23'),'history impact count')
    window.__bridgeHandleBack()
    check($('#chatScrim.open') && !changes.length,'cancel returns to the same chat sheet')
    $('#chatRows .catalog-item button').click()
    check($('#confirmDesc').textContent.includes('last grant') && !$('#confirmIdentity.hidden'),'show final grant impact')
    await runConfirmAction()
    check(changes.length===1 && changes[0].policy_revision==='7' && chatPage.data.grants[0].policy_revision==='8',
      're-read after conflicts without replay')
    $('#chatRows .catalog-item button').click()
    await runConfirmAction()
    check(changes.length===2 && changes[1].policy_revision==='8' && changes[1].sha384===agent.sha384 &&
      !changes[1].policy && !changes[1].chats.add.length && changes[1].chats.remove.join()===grant &&
      !chatPage.data.grants.length && chatPage.data.sources.length===1,'only revoke this exact grant')
    $('#chatRows .chat-action button').click()
    check($('#confirmDesc').textContent.includes('3 bindings'),'source impact includes all bindings')
    await runConfirmAction()
    check(changes.length===3 && changes[2].op==='remove_source' && changes[2].definition_id===def.id &&
      changes[2].revision===def.revision && changes[2].conversation_id===grant && height===box.offsetHeight,
      'remove one source without moving footer')
    details.sources=[{...source,source_count:1,revision:'final'}]
    await loadChatDetails()
    $('#chatRows .chat-action button').click()
    check($('#confirmTitle').textContent.includes('Delete subscription'),'no implicit last source deletion')
    await runConfirmAction()
    check(changes.length===4 && changes[3].op==='delete_definition' && changes[3].revision==='final',
      'explicit delete only for a sole source')
    drag($('#chatTitle'),0,220)
    await finishDismissal('#chatScrim')
    check(!chatPage && !box.textContent && activeThreadKey===key,'dismiss details without leaving chat')
    let resolveDetail
    callRpc=()=>new Promise(resolve=>{resolveDetail=resolve})
    const delayed=openChatDetails(key)
    window.__bridgeHandleBack()
    callRpc=detailMock
    await promptDeleteThread(key)
    resolveDetail({ok:true,data:{...details,through_id:100}})
    await delayed
    check(chatPage.data.through_id===29 && !pendingConfirmFn,'stale reads do not overwrite the new snapshot')
    $('#chatDelete').click()
    details.through_id=30
    await runConfirmAction()
    check(changes.length===5 && changes[4].thread_id===key && changes[4].through_id===29 &&
      !chatPage && !activeThreadKey,'delete history only through the reviewed boundary')
    callRpc=mock
  }

  // This is the current Manager path. Older inventories above exercise the
  // pre-split daemon and must never implicitly acquire these grants.
  {
    const mock=callRpc;
    const demo={...agent,connections:{readonly:1,act:0},policy:{approval:'phone',packages:['org.example.chat'],auto_renew:true,
      display_access:'control',acknowledge:false,shared_threads:[grant]}};
    const fixture={...inventory,scoped_permissions:true,split_permissions:true,conversation_sharing:true,
      resolved_groups:true,message_subscriptions:true,subscription_catalog:true,agents:[demo]};
    check(scopedModel({...demo.policy,shared_threads:[]}).message_packages[0]==='org.example.chat',
      'first chat in a legacy limited identity respects the existing source limit');
    const packageName='org.example.chat';
    const policyOwner={...demo,temporary_grants:{connections:2,mcp:2,viewer:1,max_seconds:null},policy:{...demo.policy,permissions:scopedModel(demo.policy)}};
    const inherited={...agent,sha384:'fd'.repeat(48),name:'inherited',policy:{approval:'phone',packages:null,display_access:'control'}};
    const expired={...inherited,sha384:'cb'.repeat(48),name:'old',expires_at:1};
    const blocked={...inherited,sha384:'fc'.repeat(48),name:'blocked',policy:{approval:'read_only',packages:[]}};
    const roster41={...fixture,grant_management:true,agents:[policyOwner,inherited,expired,blocked]};
    let lateGrants, endedRow, changes41=0;
    const connections=[false,true].map((v,i)=>({name:'synthetic <img src=x>',sha384:agent.sha384,
      handle:(i?'db':'ef').repeat(16),started_ms:Date.now(),grants:[{kind:'app',viewer:v,package:packageName,seconds:v?null:91}]}));
    callRpc=async(method,args)=>{
      if(method==='list_agents')return {ok:true,data:roster41};
      if(method==='list_launcher_apps')return {ok:true,data:{apps:{[packageName]:'<img src=x> Alpha','org.fixture.alt':'Else'}}};
      if(method==='list_temporary_grants')return {ok:true,data:{connections:[...connections]}};
      if(method==='end_temporary_connection') {
        endedRow=args;
        ++changes41;
        connections.splice(1,1);
        return {ok:true};
      }
      return {ok:false};
    };
    renderAgents(roster41);
    check(!$('#accessShortcuts').classList.contains('hidden') && $('#liveCount').textContent==='2',
      'access shortcuts count connections, not multiplexed session grants');
    await showAppsAudit();
    const auditSearch=$('#auditSearch');
    auditSearch.value='alpha';
    auditSearch.dispatchEvent(new Event('input'));
    check(all('#auditRows .audit-row').length===1 && $('#auditRows .launcher-icon')?.dataset.app===packageName &&
      $('#auditRows').textContent.includes('2 identities')
      && !$('#auditRows img') && $('#auditRows').scrollWidth<=$('#auditRows').clientWidth+1,
      'app search, inherited access, empty list, expired identity and escaped names');
    $('#auditRows button').click();
    check($('#auditDetailScrim.open') && $('#auditScrim').inert && all('#auditDetailRows article').length===2 &&
      $('#auditDetailRows').textContent.includes('Unlisted app rules') && !$('#auditDetailRows').textContent.includes('blocked'),
      'per-app access lists explicit and inherited rules');
    // Routine polls can replace the roster without changing a policy.
    renderAgents(structuredClone(roster41));
    renderAgents(structuredClone(roster41));
    $('#auditDetailRows button').click();
    check($('#accessScrim.open') && editingAgent.sha384===demo.sha384 &&
      $('#agentEditor .agent-policy').appLabels?.has(packageName),'manage the correct paired identity after polling');
    window.__bridgeHandleBack();
    check(!$('#auditDetailScrim').inert && $('#auditScrim').inert,'audit detail survives editing');
    window.__bridgeHandleBack();
    check($('#auditScrim.open') && !$('#auditScrim').inert && auditSearch.value==='alpha','audit search preserved');
    window.__bridgeHandleBack();
    await showLiveAccess();
    check(all('#grantRows article').length===2 && !$('#grantRows img') &&
      $('#grantRows').textContent.includes('Until disconnect')&&$('#grantRows').textContent.includes('2 min left')
      && $('#grantRows').scrollWidth<=$('#grantRows').clientWidth+1,'separate temporary scopes');
    $('#grantRows button').click();
    window.__bridgeHandleBack();
    check(!changes41 && !$('#grantsScrim').inert,'cancel leaves all sessions active');
    const selected=connections[1].handle;
    all('#grantRows button')[1].click();
    check($('#confirmReview').textContent.includes(packageName),'confirm exact transport grants');
    await runConfirmAction();
    check(changes41===1 && endedRow.handle===selected && endedRow.sha384===demo.sha384 &&
      all('#grantRows article').length===1,'end only reviewed connection and requery');
    window.__bridgeHandleBack();
    callRpc=async method=>method==='list_temporary_grants'?new Promise(resolve=>{lateGrants=resolve}):mock(method,{});
    const waiting41=showLiveAccess();
    window.__bridgeHandleBack();
    lateGrants({ok:true,data:{connections}});
    await waiting41;
    await finishDismissal('#grantsScrim');
    check(!livePage && !$('#grantRows').textContent,'ignore delayed grants after closing');
    callRpc=mock;
    renderAgents(fixture);
    openAccessSheet('pair');
    check($('#pairApproval .approval-mode:checked').value==='disabled','pair only by default');
    closeAccessSheet();
    openAccessSheet(0);
    const draft=()=>policyDraft($('.agent-policy'));
    const choose=(el,value)=>{
      el.click();
      const panel=$('#scopeOptionsScrim.open');
      check(panel && $('#accessScrim').inert && scrollLocked() &&
        panel.querySelector('[aria-checked=true]').value===el.value,'in-app choice matches current rule');
      check($('#scopeOptions').scrollWidth<=$('#scopeOptions').clientWidth+1,'permission options fit');
      panel.querySelector('[value='+value+']').click();
      check(!$('#scopeOptionsScrim.open') && !el.closest('.sheet-scrim').inert && scrollLocked()
        && el.value===value,'permission choice returns to the same editor');
    };
    check($('#saveAccessBtn').disabled && draft().permissions.message_packages[0]==='org.example.chat',
      'opening a legacy profile preserves its actual message limits');
    check($('.binding-stat .access-sub')?.textContent==='Bindings' && $('.binding-stat .access-sub').offsetHeight>0 &&
      $('.binding-stat').scrollWidth<=$('.binding-stat').clientWidth+1,'scoped identity has a visible binding caption');
    check(!$('#agentEditor [data-permission=progress]') && $('.by-binding').textContent.includes('Progress') &&
      $('.by-binding .scope-count').textContent==='Deny','single progress entry shows the default rule');
    const picker=$('.add-scope');
    const app=(pkg)=>$('#scopeCandidates input[value="'+pkg+'"]');
    const parent=picker.closest('.access-body');
    parent.scrollTop=112;
    const saved=parent.scrollTop;
    drag(picker,0,102);
    check(saved>0 && !picker.parentElement.querySelector('.access-body') &&
      getComputedStyle(picker.parentElement).overflowY==='visible' &&
      $('#accessScrim.open') && parent.scrollTop===saved,'app summary shares the parent scroll gesture');
    let reads=0;
    callRpc=async op=>{
      if(op==='list_agents')return {ok:true,data:fixture};
      check(op==='list_launcher_apps','only request launcher activities');
      reads++;
      return {ok:true,data:{apps:{'org.example.clock':'Clock <img src=x>', 'org.example.other':'Other',
        'org.example.chat':'Chat', 'io.local.phonebridge':'Prism Manager', 'invalid name':'test'}}};
    };
    const y=$('.viewer-mode').parentElement.offsetTop;
    await openAppPicker(picker);
    check(reads===1 && !$('#scopeCandidates img') && all('#scopeCandidates input').length===3 &&
      all('#scopeCandidates .launcher-icon').length===3 &&
      $('#scopeAppsNext').disabled && $('#accessScrim.open.covered') && $('#agentEditor').offsetHeight,
      'only offer launchable apps on demand, labels are text and parent stays mounted');
    app('org.example.clock').click();
    showRequests();
    check($('#requestsScrim.open:not([inert])') && $('#scopeAppsScrim.open.covered'),
      'approval interrupts only the top layer');
    window.__bridgeHandleBack();
    check(!$('#requestsScrim.open') && app('org.example.clock').checked && !$('#scopeAppsScrim').inert,
      'return from approvals to the exact working set');
    // Sample the actual CSS transitions, including frames that an end-state
    // assertion misses. Only the child should move, even on a quick reversal.
    const settleSheets=()=>document.getAnimations().forEach(a=>a.finish());
    const boxOf=selector=>$(selector+' .sheet').getBoundingClientRect();
    const sampleSheet=(child,parents,show,action)=>{
      settleSheets();
      const fixed=parents.map(boxOf);
      action();
      const slide=$(child+' .sheet').getAnimations().find(a=>a.transitionProperty==='transform');
      check(slide || reduceMotion.matches,'child has a slide transition');
      const duration=slide?.effect.getTiming().duration || 0;
      let last=show ? Infinity : -Infinity;
      const motions=document.getAnimations();
      for(const fraction of [0,.1,.25,.5,.8,1]){
        for(const a of motions)a.currentTime=duration*fraction;
        const y=boxOf(child).top;
        check(show ? y<=last : y>=last,'child moves in a single direction');
        last=y;
        parents.forEach((id,i)=>{
          const now=boxOf(id);
          check(now.top===fixed[i].top && now.bottom===fixed[i].bottom && now.width===fixed[i].width,
            id+' stays fixed behind '+child);
        });
      }
      settleSheets();
    };
    const parents=['#accessScrim','#scopeAppsScrim'];
    sampleSheet('#scopeEditorScrim',parents,true,()=>$('#scopeAppsNext').click());
    sampleSheet('#scopeEditorScrim',parents,false,()=>window.__bridgeHandleBack());
    check(parent.scrollTop===saved && app('org.example.clock').checked,'edit and return preserve list selection and scroll');
    $('#scopeAppsNext').click();
    check($('#scopeAppsScrim.open.covered') && !$('#scopeEditorScrim').inert &&
      $('#scopeEditorBody').offsetHeight && $('#scopeEditorScrim .sheet').offsetHeight<=$('#scopeAppsScrim .sheet').offsetHeight,
      'rule editor stacks over the live picker');
    $('.scope-editor [data-preset=auto]').click();
    const destroy=$('.scope-editor [data-permission=destroy]');
    check(!$('.scope-editor select') && destroy.textContent.includes('Automatic'),'preset updates the custom choices');
    destroy.click();
    check(all('#scopeOptions button').length===4 && $('#scopeOptionsTitle').textContent==='Destroy display',
      'action names its four rules');
    const layers=[...all('.sheet-scrim.open')];
    check(layers.length===4 && layers.filter(s=>!s.inert).length===1 &&
      layers.slice(0,-1).every(s=>s.classList.contains('covered')),'one interactive top layer');
    for(const layer of layers) layer.querySelector('.sheet').getAnimations().forEach(a=>a.finish());
    const tops=layers.map(s=>s.querySelector('.sheet').getBoundingClientRect().top);
    check(tops.every((t,i)=>!i||t>tops[i-1]+12),'stepped sheet edges');
    window.__bridgeHandleBack();
    check(destroy.value==='auto' && $('.scope-open') && !$('#scopeOptionsScrim.open'),'back cancels only rule picker');
    destroy.click();
    drag($('#scopeOptionsScrim .sheet-handle'),0,175);
    check(destroy.value==='auto' && $('.scope-open') && !$('#scopeOptionsScrim.open'),'drag cancels only rule picker');
    choose(destroy,'deny');
    check($('.scope-editor').scrollWidth<=$('.scope-editor').clientWidth+1,'app rule editor fits');
    commitAccessSheet();
    check($('.viewer-mode').parentElement.offsetTop===y && parent.scrollTop===saved &&
      !$('.scope-list') && $('.add-scope .scope-count').textContent.includes('2'),'changing app count keeps following settings in place');
    check($('#scopeAppsScrim.open:not([inert])') && appPicker.selected.size===0 &&
      !$('#scopeCandidates input:checked') && $('#scopeAppsNext').textContent==='Back to permissions' &&
      $('#scopeCandidates').scrollTop===0 && app('org.example.clock').closest('label').textContent.includes('Custom'),
      'done returns one layer to the same picker with the rule updated and selection cleared');
    check(draft().permissions.apps['org.example.clock'].swipe==='auto'&&
          draft().permissions.apps['org.example.clock'].destroy==='deny'&&
          draft().permissions.message_packages.length===1 && draft().packages.length===2,'independent app and message permissions');
    app('org.example.clock').click();
    $('#scopeAppsNext').click();
    $('.scope-editor [data-preset=session]').click();
    window.__bridgeHandleBack();
    check(draft().permissions.apps['org.example.clock'].tap==='auto' && !$('.scope-open'),'cancel application subpage');
    check(app('org.example.clock').checked && !$('#scopeAppsScrim').inert,'cancel returns to the same app selection');
    const filter=text=>{ $('#scopeSearch').value=text; renderAppPicker(true); };
    filter('CHAT');
    app('org.example.chat').click();
    filter('manually.added');
    app('manually.added').click();
    filter('');
    check(all('#scopeCandidates input:checked').length===3 && !app('org.example.other').checked,'keep multi-select across search and manual entry');
    $('#scopeAppsNext').click();
    const tap=$('.scope-editor [data-permission=tap]');
    check(tap.value==='mixed','do not overwrite different rules');
    choose(tap,'session');
    choose(tap,'mixed');
    choose($('.scope-editor [data-permission=key]'),'once');
    $('#scopeEditorDone').click();
    const changes=draft().permissions.apps;
    check(Object.keys(changes).length===3 && changes['org.example.clock'].tap==='auto' &&
      changes['org.example.chat'].tap==='session' && changes['manually.added'].tap==='deny' &&
      Object.values(changes).every(rule=>rule.key==='once') && !JSON.stringify(changes).includes('mixed'),
      'only the chosen permission changes for the selected apps, new apps start with input blocked');
    check(reads===1 && !$('#scopeCandidates input:checked') && !appPicker.selected.size,
      'two batches can be edited in one visit');
    filter('manually');
    app('manually.added').click();
    $('#scopeAppsNext').click();
    $('.scope-editor .danger').click();
    check(!draft().permissions.apps['manually.added'] && draft().packages.length===2 &&
      $('#scopeSearch').value==='manually' && !app('manually.added').checked,'remove just the selected rule and preserve search');
    $('#scopeAppsNext').click();
    check(!appPicker && !$('#accessScrim').inert && !$('#saveAccessBtn').disabled,'return to the draft for final review');
    let resume;
    callRpc=()=>new Promise(resolve=>{resume=resolve;});
    const late=openAppPicker(picker);
    window.__bridgeHandleBack();
    resume({ok:true,data:{apps:{'org.example.late':'Late'}}});
    await late;
    check(!appPicker && !$('#scopeAppsScrim.open') && !app('org.example.late'),'discard late launcher inventory');
    // Synthesize visibility notifications independently of the browser's frame clock.
    const nativeObserver=window.IntersectionObserver;
    const picture=document.createElement('canvas');
    picture.width=picture.height=72;
    const png=picture.toDataURL('image/png').split(',')[1];
    let notifyIcons, batches=0, lastIcons, lateIcons;
    window.IntersectionObserver=class {
      constructor(callback){notifyIcons=callback;}
      observe(){}
      disconnect(){}
    };
    callRpc=async(cmd,args)=>{
      if(cmd!=='list_launcher_apps')return mock(cmd,args);
      if(!args.icons)return {ok:true,data:{icon_batch:16,apps:{'org.example.clock':'Clock','org.example.timer':'Timer','org.example.other':'Other'}}};
      ++batches;
      lastIcons=args.icons;
      if(batches>1)return new Promise(resolve=>{lateIcons=resolve;});
      return {ok:true,data:{icons:{'org.example.clock':png,'org.example.timer':'<img src=x>','org.example.other':png}}};
    };
    await openAppPicker(picker);
    const slot=pkg=>app(pkg).closest('label').querySelector('.launcher-icon');
    const seen=pkg=>({target:slot(pkg),isIntersecting:true});
    notifyIcons([seen('org.example.clock'),seen('org.example.timer'),seen('org.example.chat')]);
    await new Promise(r=>setTimeout(r,100));
    check(lastIcons?.join(',')==='org.example.clock,org.example.timer' &&
      slot('org.example.clock').querySelector('img')?.src==='data:image/png;base64,'+png &&
      !slot('org.example.timer').firstChild && !slot('org.example.other').firstChild,
      'only visible launcher apps request thumbnails and only a matching PNG is applied');
    filter('clock');
    notifyIcons([seen('org.example.clock')]);
    check(slot('org.example.clock').firstChild && batches===1,'filter reuses this picker’s thumbnail');
    filter('other');
    const oldSlot=slot('org.example.other');
    notifyIcons([seen('org.example.other')]);
    await new Promise(r=>setTimeout(r,100));
    window.__bridgeHandleBack();
    window.IntersectionObserver=nativeObserver;
    lateIcons({ok:true,data:{icons:{'org.example.other':png}}});
    await Promise.resolve();
    check(!oldSlot.firstChild && !appPicker,'ignore late icons after dismissal');
    callRpc=async()=>({ok:false,error:'APP_LIST_UNAVAILABLE'});
    await openAppPicker(picker);
    filter('io.local.phonebridge');
    check(!app('io.local.phonebridge'),'no manual self selection');
    filter('unknown.example');
    check($('#scopeCandidates .app-note') && app('unknown.example'),'manual entry without device inventory');
    window.__bridgeHandleBack();
    callRpc=async()=>({ok:true,data:{apps:Object.fromEntries(Array.from({length:80},(_,i)=>['org.example.a'+i,'App '+i]))}});
    await openAppPicker(picker);
    const list=$('#scopeCandidates');
    list.scrollTop=900;
    const visibleRows=[...list.querySelectorAll('.app-row')].filter(row=>{
      const {top,bottom}=row.getBoundingClientRect(), view=list.getBoundingClientRect();
      return top>=view.top && bottom<=view.bottom;
    });
    const moving=visibleRows[1].querySelector('input').value;
    const staying=visibleRows[0].querySelector('input').value;
    const topBefore=app(staying).getBoundingClientRect().top;
    app(moving).click();
    $('#scopeAppsNext').click();
    $('#scopeEditorDone').click();
    check(Math.abs(app(staying).getBoundingClientRect().top-topBefore)<1 && !app(moving).checked,
      'scrolled multi-batch picker keeps the unedited app anchored');
    list.scrollTop=0;
    app(moving).click();
    $('#scopeAppsNext').click();
    $('.scope-editor .danger').click();
    check(list.scrollTop===0 && !app(moving).checked,'top of a long list stays fixed when rows move between sections');
    for(let i=0;i<63;i++) app('org.example.a'+i).click();
    check(appPicker.selected.size===62 && !app('org.example.a62').checked,'limit includes previously configured apps');
    list.scrollTop=180;
    drag($('.app-row'),0,165);
    check(list.scrollTop===180 && $('#scopeAppsScrim.open') && $('#scopeAppsNext').offsetHeight>=44,
      'scrolling a long app list keeps its action visible and cannot dismiss the sheet');
    const fullHeight=innerHeight;
    const ime=height=>{
      frameElement.height=height;
      frameElement.getBoundingClientRect();
      window.dispatchEvent(new Event('resize'));
    };
    $('#scopeSearch').focus({preventScroll:true});
    ime(440);
    $('#scopeAppsNext').click();
    check(!$('#scopeEditorScrim.open') && $('#scopeAppsNext').disabled,'defer editor during keyboard dismissal');
    ime(fullHeight);
    check($('#scopeEditorScrim.open') && $('#scopeEditorBody').offsetHeight,'edit at the restored viewport');
    window.__bridgeHandleBack();
    $('#scopeSearch').focus({preventScroll:true});
    ime(440);
    $('#scopeAppsNext').click();
    drag($('#scopeAppsTitle'),0,235);
    ime(fullHeight);
    check(!appPicker && !$('#scopeEditorScrim.open') && draft().packages.length===2,
      'drag closes the scrolled list and cancels any queued editor before resize');
    const id='b:'+'1'.repeat(32);
    callRpc=()=>new Promise(resolve=>{resume=resolve;});
    const loading=openScopeEditor($('.by-binding'),'bindings');
    choose($('.scope-editor [data-permission=progress]'),'session');
    settleSheets();
    const waitingHeight=boxOf('#scopeEditorScrim').height;
    resume({ok:true,data:{subscriptions:Array.from({length:12},(_,i)=>({
      binding_id:'b:'+i.toString(16).padStart(32,'0'),subscription:'report'+i}))}});
    await loading;
    const editorList=$('#scopeEditorBody');
    check(boxOf('#scopeEditorScrim').height===waitingHeight && editorList.scrollHeight>editorList.clientHeight &&
      $('.scope-editor [data-permission=progress]').value==='session',
      'late binding results scroll instead of resizing the live editor');
    window.__bridgeHandleBack();
    check(draft().permissions.progress==='deny','cancelling the combined editor discards default changes');
    callRpc=async (op,q)=>({ok:op==='manage_subscriptions'&&q.sha384===agent.sha384,data:{
      subscriptions:[{binding_id:id,subscription:'daily <img onerror=1>'}]}});
    await openScopeEditor($('.by-binding'),'bindings');
    check($('#accessScrim.open.covered') && $('#agentEditor').offsetHeight && $('#scopeEditorScrim.open') &&
      $('#scopeEditorScrim .sheet').offsetHeight<$('#accessScrim .sheet').offsetHeight,'short binding editor leaves permissions visible');
    check(!$('.scope-editor img') && $('.binding-options .scope-choice').value==='inherit','binding editor escapes labels');
    sampleSheet('#scopeOptionsScrim',['#accessScrim','#scopeEditorScrim'],true,()=>$('.binding-options .scope-choice').click());
    check(all('#scopeOptions button').length===5 && !$('#scopeOptionsTitle img') &&
      $('#scopeOptionsTitle').textContent.includes('daily <img'),'binding name escaped and default available');
    sampleSheet('#scopeOptionsScrim',['#accessScrim','#scopeEditorScrim'],false,()=>$('#scopeOptionsScrim').click());
    choose($('.binding-options .scope-choice'),'auto');
    commitAccessSheet();
    check($('.by-binding .scope-count').textContent==='Deny+1','one override and default visible together');
    callRpc=async()=>({ok:false});
    await openScopeEditor($('.by-binding'),'bindings');
    choose($('.scope-editor [data-permission=progress]'),'once');
    commitAccessSheet();
    check(draft().permissions.progress==='once' && draft().permissions.bindings[id]==='auto' &&
      $('.by-binding').scrollWidth<=$('.by-binding').clientWidth+1,'default available on failure, existing overrides retained');
    await openScopeEditor($('.by-binding'),'bindings');
    choose($('.scope-editor [data-permission=progress]'),'deny');
    commitAccessSheet();
    const before=JSON.stringify(draft());
    const body=$('#accessScrim .access-body');
    body.scrollTop=102;
    const lastScroll=body.scrollTop;
    await openScopeEditor($('.open-preview'),'preview');
    const preview=$('.scope-editor');
    check($('#scopeEditorTitle').textContent==='After saving' && preview.textContent.includes('org.example.clock')
      && preview.textContent.includes('Automatic') && preview.textContent.includes('Click & drag')
      && !preview.querySelector('img,select') && !preview.innerHTML.includes(id)
      && preview.textContent.includes('daily <img onerror=1>'),'draft preview shows effective rules and escapes binding names');
    check(preview.querySelector('.access-delta .expand') && preview.scrollWidth<=preview.clientWidth+1,'preview change list fits');
    const sample41=JSON.parse(initialAccess), diff41=JSON.parse(initialAccess);
    diff41.packages=null;
    diff41.permissions.apps[packageName].tap='deny';
    diff41.shared_threads=['c_'+'1'.repeat(32)];
    const markup41=accessChanges(sample41,diff41);
    check(markup41.includes('Allow apps outside this list enabled') && markup41.includes('Tap · Per session → Deny') &&
      markup41.includes('chats shared') && markup41.includes('chats unshared') && !markup41.includes('c_1111'),
      'preview distinguishes additions and removed grants even with the same shared count');
    commitAccessSheet();
    check(JSON.stringify(draft())===before && !$('#saveAccessBtn').disabled && body.scrollTop===lastScroll,
      'preview returns to the same unsaved draft and scroll position');
    const mixed=effectiveApp({...uniformRules('auto'),tap:'once',text:'deny',submit:'session'},true,'control');
    const actions=Object.fromEntries(mixed.actions);
    check(actions.Drag==='once'&&actions['Tap send']==='once'&&actions.Enter==='session'
      &&actions['Type & submit']==='deny'&&!mixed.desktop.includes('Click & drag')
      &&mixed.desktop.includes('Scroll')&&!mixed.desktop.includes('Type text'),'effective composite and desktop permissions');
    commitAccessSheet();
    check($('#confirmSheetScrim.open')&&$('#confirmReview .access-delta')&&$('#confirmReview').textContent.includes('Click & drag')&&
      $('#confirmReview').textContent.includes('daily <img')&&!$('#confirmReview img'),'review before save');
    window.__bridgeHandleBack();
    check(JSON.stringify(draft())===before,'review cancel preserves draft');
    $('.display-access[value=off]').click();
    const p=draft();
    check(p.display_access==='off'&&p.acknowledge&&p.permissions.progress==='deny'&&
      p.permissions.bindings[id]==='auto'&&p.permissions.viewer==='off'&&!p.permissions.viewer_destroy,'message-only policy with a stable binding override');
    check($('#accessScrim .access-body').scrollWidth<=$('#accessScrim .access-body').clientWidth+1,'permission overview fits');
    await openScopeEditor($('.open-preview'),'preview');
    check(!preview.textContent.includes('org.example.clock') && !preview.textContent.includes('Click & drag')
      && preview.textContent.includes('No display') && preview.textContent.includes('daily <img'),'hidden actions stay inactive');
    window.__bridgeHandleBack();
    check(!$('.scope-open') && draft().display_access==='off','back from preview');
    closeAccessSheet();
    const op={...queue[0],name:agent.name,sha384:agent.sha384,seconds:25,request:'12'.repeat(32),
      operation:{kind:'once',tool:'destroy',viewer:true,package:'org.example.clock'}};
    const review=operationCard(op);
    check(review.includes('Desktop viewer') && review.includes('Destroy display')&&!review.includes('grant-slider'),'viewer destruction is a one-off decision');
    check(operationCard({...op,operation:{kind:'session',tool:'tap',package:'com.tencent.mobileqq'}}).includes('per-session actions'),
      'app approval explains which operations are included');
    const blind=operationCard({...op,operation:{kind:'unidentified_tap_session',package:'com.tencent.mobileqq',display_id:3},
      duration_options:[{minutes:10},{minutes:30},{minutes:60},{minutes:120},{minutes:240},{minutes:480},'until_disconnect']});
    check(blind.includes('Unidentified tap') && blind.includes('purchase') && blind.includes('grant-slider') && blind.includes('#3'),
      'blind tap session explains risk, duration and display');
    {
      const tap={...op,operation:{kind:'unidentified_tap_session',package:'com.tencent.mobileqq',display_id:3},
        tap_review:{reason:'unidentified',display_id:3,package:'com.tencent.mobileqq',x:9,y:2,tap:'auto',unidentified_tap:'session'}};
      check(!operationCard({...tap,tap_review:{...tap.tap_review,display_id:0}}).includes('tap-open'),
        'no main display preview');
      check(operationCard({...tap,tap_review:{...tap.tap_review,tap:'once',unidentified_tap:'auto'}})
        .includes('Limited by Tap · Ask each time'),'ordinary tap constraints remain visible');
      const canvas=document.createElement('canvas');
      canvas.width=20; canvas.height=10;
      const frame={ok:true,data:{width:20,height:10,x:9,y:2,jpeg:canvas.toDataURL('image/jpeg').split(',')[1]}};
      callRpc=async(cmd,args)=>{
        check(cmd==='preview_tap' && args.request===op.request && args.sha384===agent.sha384 &&
          Object.keys(args).length===2,'owner requests a preview by pending request and pin only');
        return frame;
      };
      renderOperations([tap]);
      showSheet($('#requestsScrim'));
      const open=$('.tap-open');
      check(open && $('.tap-review').textContent.includes('Tap · Automatic') &&
        $('.tap-review').textContent.includes('Unidentified tap · Per session') && !$('.tap-frame'),
        'explain effective tap rules before requesting any image');
      await previewTap(open);
      for(let n=0;n<20 && !$('.tap-frame');n++)await new Promise(r=>setTimeout(r,20));
      const mark=$('.tap-frame');
      check(mark?.querySelector('img') && mark.style.getPropertyValue('--x')==='47.5%' &&
        mark.style.getPropertyValue('--y')==='25%' && !$('.tap-review').closest('.approval-request').querySelector('.btn-primary').disabled,
        'preview places a marker at pixel center before enabling approval');
      renderOperations([tap]);
      check($('.tap-frame')===mark,'polling preserves the preview');
      window.__hideTapPreview();
      check(!$('.tap-screen img') && !shownTap && open.getAttribute('aria-expanded')==='false','hide removes preview');
      let finish;
      callRpc=()=>new Promise(resolve=>{finish=resolve});
      const late=previewTap(open);
      renderOperations([]);
      finish(frame);
      await late;
      check(!shownTap && !$('.tap-screen img'),'late frame after expiry is discarded');
      closeUtility($('#requestsScrim'));
    }
    check(operationCard({...op,operation:{kind:'session',tool:'ack_shared_messages'}}).includes('Only this binding'),
      'progress approval explains binding scope');
    callRpc=mock;
  }

  // The catalog is owner-only. Exercise the same nested picker from both
  // the standalone library and one identity with two other policy users.
  {
    const mock=callRpc, one='1'.repeat(32), two='2'.repeat(32);
    const pkg='org.example.clock', alt='org.example.notes';
    const name='Team <img src=x>', apps={[pkg]:uniformRules('session')};
    const report={...inventory,scoped_permissions:true,split_permissions:true,grant_management:true,
      unidentified_tap_apps:[pkg],
      conversation_sharing:true,consumer_groups:true,app_policies:true,message_subscriptions:true,subscription_catalog:true,
      agents:[{...agent,policy_revision:'8',app_policies:[name],policy:{
        approval:'phone',display_access:'control',acknowledge:false,shared_threads:[],packages:[pkg],
        permissions:{apps,bindings:{},progress:'deny',viewer:'off',viewer_destroy:false,message_packages:null}}}]};
    const data={revision:'v1',policies:{[one]:{title:name,apps},[two]:{title:'Office',apps:{[alt]:uniformRules('deny')}}},
      identities:[{sha384:agent.sha384,name:agent.name,current:true,policy_revision:'8',policies:[one],paused:false},
        {sha384:'b'.repeat(96),name:'south',current:true,policy_revision:'2',policies:[one],paused:false}]};
    let writes=0, body, stale=false;
    callRpc=async(cmd,q)=>{
      if(cmd==='list_agents')return {ok:true,data:report};
      if(cmd==='list_launcher_apps')return {ok:true,data:{apps:{[pkg]:'Clock',[alt]:'Notes'}}};
      check(cmd==='manage_app_policies','dedicated policy command '+cmd);
      if(q.op==='list')return {ok:true,data:structuredClone(data)};
      check(q.revision===data.revision,'same version during review');
      if(q.op==='preview'){
        body=q.change;
        if(stale)return {ok:false,error:'POLICY_CHANGED'};
        const affected=data.identities.filter(r=>body.op==='assign'?r.sha384===body.sha384:r.policies.includes(body.id));
        check(body.op!=='delete' || !affected.length,'never request deletion of an assigned policy');
        return {ok:true,data:{before:apps,after:q.change.apps||{},review:'exact',
          affected:affected.map(r=>({name:r.name,was:'control',now:'control',viewer_was:'off',viewer_now:'off'}))}};
      }
      check(q.op==='commit' && q.review==='exact' && JSON.stringify(body)===JSON.stringify(q.change),'commit exact review');
      if(stale)return {ok:false,error:'POLICY_CHANGED'};
      ++writes;
      data.revision='v'+(writes+1);
      if(body.op==='delete')delete data.policies[body.id];
      else {
        const user=data.identities.find(r=>r.sha384===body.sha384);
        user.policies=body.policies;
        user.paused=body.paused;
        user.policy_revision=String(Number(user.policy_revision)+1);
        if(user.sha384===agent.sha384){
          report.agents[0].policy_revision=user.policy_revision;
          report.agents[0].app_policies=user.policies.map(id=>data.policies[id].title).sort();
        }
      }
      return {ok:true,data:structuredClone(data)};
    };
    renderAgents(report);
    check($('#appPolicyLink').textContent.includes('App policies') && !$('#appPolicyLink.hidden'),'library shortcut visible');
    data.identities[1].current=false;
    await openAppLibrary();
    editAppPolicy(appLibrary.ids.indexOf(one));
    $('#policyDelete').click();
    check($('#policyRemoveRows').textContent.includes('Inactive') && all('#policyRemoveRows button').length===1 &&
      $('#policyRemoveDone').disabled && !body,'inactive references block deletion without offering an invalid assignment');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    data.identities[1].current=true;
    await openAppLibrary();
    check(!$('#policyListBody img') && $('#policyListBody').textContent.includes(name),'library escapes policy titles');
    editAppPolicy(appLibrary.ids.indexOf(one));
    check($('#policyEditTitle').textContent.includes('shared') && $('#policyEditBody').textContent.includes('south'),
      'edit names every linked identity');
    check($('#policyDelete').offsetWidth>0 && !$('#policyDelete').disabled &&
      $('#policyEditScrim .access-footer').scrollWidth<=$('#policyEditScrim .access-footer').clientWidth+1,
      'an assigned policy has a visible delete action in the fixed footer');
    $('#policyDelete').click();
    check($('#policyRemoveScrim.open:not([inert])') && $('#policyEditScrim.open[inert]') &&
      $('#policyRemoveDone').disabled && all('#policyRemoveRows button').length===2 &&
      !$('#policyRemoveBody img') && $('#policyRemoveName').textContent===name && !body,'delete lists references before any request');
    window.__bridgeHandleBack();
    check($('#policyEditScrim.open:not([inert])') && !$('#policyRemoveScrim.open'),'back returns to the editor');
    await openAppPicker($('#policyApps .scope-link'));
    $('#scopeCandidates input[value="'+pkg+'"]').click();
    $('#scopeAppsNext').click();
    const unknownTap=$('.scope-editor [data-permission=unidentified_tap]');
    check(unknownTap?.value==='once','existing apps keep separate review for unidentified taps');
    check(!appPreset(pkg,uniformRules('auto')) && appPreset(pkg,uniformRules('deny'))==='deny',
      'a protected app without an explicit override is never labelled fully automatic');
    unknownTap.click();
    $('#scopeOptions [value=deny]').click();
    $('.scope-editor [data-preset=deny]').click();
    $('.scope-editor [data-preset=auto]').click();
    check(unknownTap.value==='deny','view and automatic presets respect an explicit coordinate ban');
    unknownTap.click();
    $('#scopeOptions [value=once]').click();
    $('.scope-editor [data-preset=auto]').click();
    check(unknownTap.value==='once','the general automatic preset cannot approve unidentified taps');
    unknownTap.click();
    check($('#scopeOptions').textContent.includes('purchase'),'explain unidentified tap risk before choosing');
    $('#scopeOptions [value=session]').click();
    check(unknownTap.value==='session','explicit session rule');
    $('.scope-editor [data-preset=session]').click();
    $('.scope-editor [data-permission=tap]').click();
    check($('#scopeOptionsScrim.open') && !$('#accessScrim.open'),'standalone policy choices without identity editor');
    $('#scopeOptions [value=once]').click();
    $('#scopeEditorDone').click();
    check(!$('#scopeCandidates input:checked') && $('#scopeAppsScrim.open') && appLibrary.editor.card.scope.apps[pkg].tap==='once'
      && appLibrary.editor.card.scope.apps[pkg].unidentified_tap==='session' && unknownTapRule(appLibrary.editor.card.scope.apps[pkg])==='once',
      'catalog edits just the selected rules and returns to the list');
    const dragRule=unidentified_tap=>Object.fromEntries(effectiveApp(
      {...uniformRules('auto'),unidentified_tap},true,'control',pkg).actions)['Short drag'];
    check(dragRule('auto')==='once' && dragRule('deny')==='deny','protected short drag follows the stricter gate');
    $('#scopeAppsNext').click();
    check($('#policyDelete').disabled,'an unsaved rule cannot be silently discarded by a deletion');
    $('#policyEditDone').click();
    await Promise.resolve();
    check($('#confirmSheetScrim.open') && $('#confirmReview').textContent.includes('south') &&
      $('#confirmReview').textContent.includes('Ask each time') && body.op==='edit' && body.id===one,
      'shared policy displays the action diff and affected identities');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    check(!appLibrary && !writes && !$('#policyListScrim.open'),'back discards only local drafts');
    openAccessSheet('pair');
    check(all('#pairApproval .approval-mode').length===1 && $('#pairApproval .approval-mode:checked').value==='disabled',
      'fresh pairing cannot grant unrestricted display access');
    closeAccessSheet();
    openAccessSheet(0);
    const entry=$('.linked-policies button');
    check(entry && !$('#agentEditor .display-access') && !$('#agentEditor .other-apps') &&
      !$('#agentEditor img') && $('.linked-policies').textContent.includes(name),'identity links policies instead of global app controls');
    await openAppLibrary(entry);
    $('#policyListDone').click();
    check($('#policyEditScrim.open') && $('#policyEditDone').disabled && !$('#policyCopy') && !$('#policyDelete').offsetWidth,
      'a new assignment starts with no apps and requires a name');
    $('#policyName').value='办公工具';
    await openAppPicker($('#policyApps .scope-link'));
    $('#scopeCandidates input[value="'+alt+'"]').click();
    $('#scopeAppsNext').click();
    $('.scope-editor [data-preset=session]').click();
    $('#scopeEditorDone').click();
    $('#scopeAppsNext').click();
    $('#policyEditDone').click();
    await Promise.resolve();
    check(body.op==='create' && body.title==='办公工具' && body.apps[alt].tap==='session' &&
      !body.apps[pkg] && body.sha384===agent.sha384 && $('#confirmSheetScrim.open'),
      'a new policy uses the exact identity and only selected apps');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    const first=$('#policyListBody input[value="'+one+'"]');
    check(first.checked && !$('#policyPause').checked && !$('#policyAskUnlisted').checked,'existing assignment, default block');
    $('#policyAskUnlisted').click();
    $('#policyListDone').click();
    await Promise.resolve();
    check(body.op==='assign' && body.ask_unlisted && !body.paused && body.policies[0]===one,
      'an identity may ask without changing a shared rule');
    window.__bridgeHandleBack();
    $('#policyPause').click();
    check($('#policyAskUnlisted').disabled && $('#policyAskUnlisted').checked,'pause keeps the inactive opt-in');
    $('#policyPause').click();
    $('#policyAskUnlisted').click();
    first.closest('.audit-row').querySelector('button').click();
    $('#policyCopy').click();
    check(!$('#policyDelete').offsetWidth,'a copy cannot delete its source');
    $('#policyEditDone').click();
    await Promise.resolve();
    check(body.op==='copy' && body.sha384===agent.sha384 && body.id===one &&
      $('#confirmReview').textContent.includes('original stays intact'),'fork replaces only this assignment');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    $('#policyPause').click();
    $('#policyListDone').click();
    await Promise.resolve();
    check(body.op==='assign' && body.paused && body.policies[0]===one,'pause keeps assignments');
    window.__bridgeHandleBack();
    $('#policyPause').click();
    $('#policyListBody input[value="'+two+'"]').click();
    stale=true;
    $('#policyListDone').click();
    await Promise.resolve();
    check(!$('#confirmSheetScrim.open') && !writes && all('#policyListBody input:checked').length===2,
      'a stale draft cannot commit and never auto-retries');
    stale=false;
    $('#policyListDone').click();
    await Promise.resolve();
    await runConfirmAction();
    check(writes===1 && body.policies.length===2 && editingAgent.policy_revision==='9' &&
      $('#policyListScrim.open') && $('#agentEditor .linked-policies').textContent.includes('Office'),
      'multi-assign publishes once and refreshes the covered identity form');
    check($('#policyListBody').scrollWidth<=$('#policyListBody').clientWidth+1,'policy list fits the viewport');
    window.__bridgeHandleBack();
    check($('#accessScrim.open:not([inert])') && $('#saveAccessBtn').disabled,'return to clean identity form');
    window.__bridgeHandleBack();
    check(!scrollLocked(),'closing the entire policy stack releases scroll lock');
    const origin=report.agents[0];
    origin.app_sources={[pkg]:1};
    await showAppsAudit();
    showAppOwners(auditPage.items.findIndex(item=>item.pkg===pkg));
    check($('#auditDetailRows').textContent.includes('App policy · '+name) && !$('#auditDetailRows img'),
      'app audit traces the effective rule to the correct escaped policy name');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    // A shared policy can only be deleted after a separate, reviewed change
    // to each current assignment. The phone returns a new revision each time.
    data.identities[1].paused=true;
    openAccessSheet(0);
    await openAppLibrary($('.linked-policies button'));
    editAppPolicy(appLibrary.ids.indexOf(one));
    $('#policyDelete').click();
    const detach=async i=>{all('#policyRemoveRows button')[i].click(); await Promise.resolve();};
    await detach(1);
    check(body.op==='assign' && body.sha384===data.identities[1].sha384 && body.paused && !body.policies.length &&
      $('#confirmReview').textContent.includes('south') && !$('#confirmReview').textContent.includes(agent.name),
      'unassignment preserves pause and only targets the selected identity');
    window.__bridgeHandleBack();
    check($('#policyRemoveScrim.open:not([inert])') && writes===1,'cancelling leaves both references');
    await detach(0);
    stale=true;
    await runConfirmAction();
    check(writes===1 && all('#policyRemoveRows button').length===2 && $('#policyRemoveDone').disabled,
      'stale commit cannot drop an assignment or start deletion');
    stale=false;
    await detach(0);
    check(body.policies.length===1 && body.policies[0]===two && !body.paused,'other policies stay assigned');
    await runConfirmAction();
    check(writes===2 && editingAgent.policy_revision==='10' && all('#policyRemoveRows button').length===1 &&
      $('#policyRemoveDone').disabled && $('#policyRemoveRows').textContent.includes('south') &&
      !$('#policyListBody input[value="'+one+'"]').checked,'refreshes the removal sheet and underlying identity');
    await detach(0);
    await runConfirmAction();
    check(writes===3 && !$('#policyRemoveDone').disabled && !$('#confirmSheetScrim.open') &&
      data.policies[one] && data.identities[1].paused,'last unassignment never deletes automatically');
    $('#policyRemoveDone').click();
    await Promise.resolve();
    check(body.op==='delete' && body.id===one && $('#confirmOkBtn.btn-danger') &&
      $('#confirmTitle').textContent.includes(name) && !$('#confirmTitle img'),'deletion needs a separate exact review');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    check($('#policyEditScrim.open:not([inert])') && $('#policyEditBody').textContent.includes('No assignments'),
      'cancelling final deletion retains the policy and updates its editor');
    $('#policyDelete').click();
    await Promise.resolve();
    await runConfirmAction();
    check(writes===4 && !data.policies[one] && data.policies[two] && $('#policyListScrim.open:not([inert])') &&
      !$('#policyRemoveScrim.open, #policyEditScrim.open'),'deletes only the unused policy and returns to the list');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    check(!scrollLocked(),'deletion releases the full stack');
    // A CLI-issued identity can still have a global scope before its first
    // assignment. Never imply that no policies means no access in this case.
    delete origin.app_policies;
    delete origin.app_sources;
    origin.policy={approval:'phone',display_access:'control',packages:null,shared_threads:[]};
    data.identities[0].policies=[];
    renderAgents(report);
    openAccessSheet(0);
    check($('.linked-policies').textContent.includes('Global app limits apply'),'CLI scope shown on identity');
    await openAppLibrary($('.linked-policies button'));
    check($('#policySelected').textContent.includes('Global app limits apply') &&
      !$('#policySelected').textContent.includes('blocked'),'unassigned CLI scope is not reported as denied');
    window.__bridgeHandleBack();
    window.__bridgeHandleBack();
    callRpc=mock;
    renderAgents(inventory);
  }

  // Rotate with the sheet open. A keyboard also leaves very little vertical space.
  openRuleSheet()
  $('#ruleFilters').open=true
  const form=$('#ruleSheetScrim .access-body')
  frameElement.width=640
  frameElement.height=340
  frameElement.getBoundingClientRect()
  layoutSheets()
  document.getAnimations().forEach(a=>a.finish())
  const save=$('#btnSaveRule')
  const saveTop=save.getBoundingClientRect().top
  form.scrollTop=200
  check(innerHeight===340 && form.scrollTop>0 && form.clientHeight>=80 &&
    save.getBoundingClientRect().top===saveTop && save.getBoundingClientRect().bottom<=innerHeight,
    'expanded rule fields scroll independently of the action in landscape '+[innerHeight,form.scrollTop,form.clientHeight,saveTop,save.getBoundingClientRect().bottom])
  drag($('#ruleSheetTitle'),0,180)
  check(!scrollLocked() && !$('main').inert,'drag dismisses scrolled capture rules and restores navigation')
  openUtility('noteScrim')
  const note=$('#noteScrim .editor')
  note.scrollTop=150
  const offset=note.scrollTop
  openConfirm('Check','Synthetic content '.repeat(180),()=>{})
  document.getAnimations().forEach(a=>a.finish())
  const confirm=$('#confirmSheetScrim .confirm-body')
  confirm.scrollTop=180
  drag($('#confirmDesc'),0,170)
  check($('main').inert && $('.topbar').inert && confirm.scrollTop>0 && $('#confirmSheetScrim.open') &&
    $('#confirmOkBtn').getBoundingClientRect().bottom<=innerHeight,'confirmation scroll cannot dismiss or hide actions')
  window.__bridgeHandleBack()
  check(offset>0 && $('#noteScrim.open:not([inert])') && note.scrollTop===offset,'scrolled parent note survives confirmation')
  window.__bridgeHandleBack()
  check(!scrollLocked() && !$('main').inert && !$('.topbar').inert,'unlock after last sheet')
}

function checkViewport(dir, width, height) {
  // Chromium may clamp the outer window to 500px. Give the actual document
  // its own viewport so narrow layouts and the sticky offsets are exercised.
  const file = join(dir, 'test.html')
  const theme = width === 360 ? 'light' : 'dark'
  const script = `<script>(${exercise.toString()})(${width}, "${theme}").then(
    () => parent.document.body.dataset.result = 'pass',
    err => parent.document.body.dataset.result = err.message
  )</script>`
  const page = html.replace('__INITIAL_THEME__', theme)
    .replace('</head>', '<script>window.initialBackground=getComputedStyle(document.documentElement).backgroundColor</script></head>')
    .replace('</body>', () => script + '</body>')
  const src = page.replaceAll('&', '&amp;').replaceAll('"', '&quot;')
  writeFileSync(file, `<!doctype html><meta charset="utf-8"><body>
    <iframe width="${width}" height="${height}" srcdoc="${src}"></iframe></body>`)
  const dom = execFileSync(process.env.CHROME || 'google-chrome-stable', [
    '--headless', '--no-first-run', '--disable-background-networking', '--disable-component-update',
    '--disable-gpu', '--window-size=640,1000', '--virtual-time-budget=4000',
    '--user-data-dir=' + join(dir, 'profile'), '--dump-dom', pathToFileURL(file).href
  ], {encoding:'utf8', timeout:25000, stdio:['ignore', 'pipe', 'pipe']})
  const result = dom.match(/<body[^>]*data-result="([^"]+)"/)?.[1]
  assert.equal(result, 'pass', `${width}×${height}: ${result || 'test did not finish'}`)
}

const dir = mkdtempSync(join(tmpdir(), 'prism-inbox-'))
try {
  for (const [width, height] of [[320,760], [360,780], [412,860]]) checkViewport(dir, width, height)
  console.log('Manager layout, gestures, approvals and inbox passed at 320, 360 and 412px plus landscape sheets')
} finally {
  rmSync(dir, {recursive:true, force:true, maxRetries:3})
}
