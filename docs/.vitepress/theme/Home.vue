<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useData, withBase } from 'vitepress'

const { lang } = useData()
const en = computed(() => lang.value === 'en')
const go = (page: string) => withBase((en.value ? '/en/' : '/') + page + '.html')
const features = computed(() => en.value ? [
  ['display', 'displays', 'Watch a task', 'Watch a virtual display on Linux or in a phone bubble. Take over whenever you need to.'],
  ['capture', 'inbox', 'Catch up on messages', 'Choose which notifications to share. Let multiple agents pick up where the last one stopped.'],
  ['manager', 'permissions', 'Choose what to allow', 'Grant access by app and action. Review requests on your phone and end a session at any time.']
] : [
  ['display', 'displays', '在副屏看它操作', '应用在独立副屏运行。用电脑投屏或手机气泡查看进度，随时可以接手。'],
  ['capture', 'inbox', '从通知整理摘要', '选几个想看的会话，让不同设备上的助手共用进度，接着上次的地方读。'],
  ['manager', 'permissions', '你决定它能做什么', '按应用设置点按、输入等权限。在手机上核对请求，随时结束授权。']
])
const routes = computed(() => en.value ? [
  ['root', 'Rooted Android', 'Install the phone service'],
  ['shell', 'Android without root', 'Start with ADB or Shizuku'],
  ['gateway', 'Linux desktop or SSH', 'Connect through Gateway'],
  ['termux', 'Termux on the phone', 'Use loopback, no desktop required']
] : [
  ['root', '已 root 的 Android', '安装手机服务'],
  ['shell', '非 root 的 Android', '用 ADB 或 Shizuku 启动'],
  ['gateway', 'Linux 桌面或 SSH', '通过 Gateway 连接'],
  ['termux', '手机上的 Termux', '本机直连，电脑无需常驻']
])

// Only the decoration changes with the season. The guide also works without JS.
const season = ref(1)
onMounted(() => { season.value = Math.floor(((new Date().getMonth() + 10) % 12) / 3) })
</script>

<template>
  <div class="prism">
    <section class="intro">
      <div class="pitch">
        <span class="kicker"><span class="spectrum"></span>Prism <span class="sep">/</span> Android MCP</span>
        <h1 v-if="en">Give your AI agent<br><em>an Android phone.</em></h1>
        <h1 v-else>让 AI 助手用上<br><em>你的 Android 手机</em></h1>
        <p v-if="en">Run apps and summarize notifications through MCP. Connect from Linux or Termux and manage access on your phone.</p>
        <p v-else>通过 MCP 操作应用、总结通知。<br>从 Linux 或 Termux 接入，在手机上管理权限。</p>
        <div class="actions">
          <a class="try" :href="go('start')">{{ en ? 'Try Calculator' : '从计算器开始' }} <span>→</span></a>
          <a class="get" :href="go('build')">{{ en ? 'Get Prism' : '获取安装文件' }}</a>
        </div>
      </div>
      <div class="scene" aria-hidden="true" :class="'season-' + season">
        <img :src="withBase('/meadow.svg')" width="640" height="460" alt="" fetchpriority="high">
        <i v-for="n in 9" :key="n" :style="{left: (11 + 37*n%81) + '%', top: (17 + 23*n%60) + '%', animationDelay: -n*1.7+'s'}"></i>
      </div>
    </section>
    <section class="choices" :aria-label="en ? 'What you can do' : '主要功能'">
      <a v-for="[icon, slug, name, description] of features" :key="slug" :href="go(slug)">
        <img :src="withBase('/' + icon + '.svg')" width="50" height="50" alt="">
        <h2>{{ name }} <span>↗</span></h2>
        <p>{{ description }}</p>
      </a>
    </section>
    <section class="paths">
      <div>
        <h2>{{ en ? 'Choose your setup' : '选择你的使用环境' }}</h2>
        <p>{{ en ? 'Both modes support phone approvals. Choose how to start the service, then connect a client.' : '两种模式都能在手机审批。先选手机服务的启动方式，再连接客户端。' }}</p>
        <a :href="go('overview')">{{ en ? 'How the pieces fit together' : '看架构图，了解每个组件' }} →</a><br>
        <a :href="go('clients')">{{ en ? 'MCP client settings' : '配置 MCP 客户端' }} →</a>
      </div>
      <ul>
        <li v-for="[slug, name, note] of routes" :key="slug">
          <a :href="go(slug)"><strong>{{ name }}</strong><span>{{ note }}</span><b>→</b></a>
        </li>
      </ul>
    </section>
  </div>
</template>
