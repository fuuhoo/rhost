<script setup lang="ts">
import { defineAsyncComponent, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import TitleBar from './components/TitleBar.vue'
import WbTitleBar from './components/wb/WbTitleBar.vue'
import HomeView from './views/HomeView.vue'
import Workbench from './views/Workbench.vue'
import StatusBar from './components/wb/StatusBar.vue'
import RightIconRail from './components/RightIconRail.vue'
import RightPanel from './components/RightPanel.vue'
import KeysModal from './components/KeysModal.vue'
import PasswordModal from './components/PasswordModal.vue'
import HostKeyModal from './components/HostKeyModal.vue'
import ConfirmModal from './components/ConfirmModal.vue'
import AppToast from './components/AppToast.vue'
import { installGlobalShortcuts } from './lib/shortcuts'
import { installPageCopy } from './lib/pageCopy'
import { startExternalLinks } from './lib/externalLinks'
import { startToolboxSessionBroadcast } from './lib/toolboxWindowSync'
import { appView, hideChromeWhenFullscreen, initFullscreenWatcher, rightPanelMaximized, rightPanelVisible } from './stores/session'
import { loadHosts, showNewConn } from './stores/hosts'
import { loadJumpRoutes } from './stores/jumps'
import { savedSettings, showSettings } from './stores/settings'
import { showGroupModal } from './stores/groups'
import { showPalette, showToolbox } from './lib/uiBus'
import { loadAppConfig } from './stores/appConfig'
import { initGlobalErrorReporting, syncLogConfig } from './stores/applog'
import { initOverlayWatcher } from './stores/desktop'
import { appWindow, detectPlatform } from './lib/tauri'

// 大弹窗懒加载：关闭时不挂载（不占 DOM）、代码拆出主包延迟解析；
// 打开标志置 true 才挂载，配合各弹窗 watch immediate 完成开屏初始化。
const NewConnectionModal = defineAsyncComponent(() => import('./components/NewConnectionModal.vue'))
const SettingsModal = defineAsyncComponent(() => import('./components/SettingsModal.vue'))
const GroupModal = defineAsyncComponent(() => import('./components/GroupModal.vue'))
const PaletteModal = defineAsyncComponent(() => import('./components/PaletteModal.vue'))
const ToolboxModal = defineAsyncComponent(() => import('./components/wb/ToolboxModal.vue'))

// 标题栏跨平台策略：根节点按平台挂 class，CSS 据此切换安全区方向
// - platform-macos：左侧为原生红绿灯预留安全区（Overlay 模式）
// - platform-windows / platform-linux：右侧渲染前端自绘窗口控制按钮
const platformClass = `platform-${detectPlatform()}`

// macOS 原生全屏后红绿灯隐藏（悬停才浮现），左侧安全区预留失效——
// 挂 is-fullscreen class 供 CSS 取消预留，避免 logo 左侧留白
const isFullscreen = ref(false)

onMounted(async () => {
  if (detectPlatform() !== 'macos') return
  const w = await appWindow()
  if (!w) return
  isFullscreen.value = await w.isFullscreen()
  const unlisten = await w.onResized(async () => {
    isFullscreen.value = await w.isFullscreen()
  })
  onBeforeUnmount(unlisten)
})

// 工作台挂载闩锁：一旦进入过工作台就永久保持挂载（v-show 保活终端状态），
// 即使关闭全部会话停留在空态也不卸载
const workbenchMounted = ref(false)
watch(appView, v => { if (v === 'workbench') workbenchMounted.value = true }, { immediate: true })

// Splash 最短展示时长（ms）：设置项 splashDurationMs（200~5000，消费侧夹取防手改配置文件越界），
// 生产构建过快时补齐，避免启动画面一闪而过；呼吸动画不受影响。
// 注意：必须在 await loadAppConfig() hydrate 之后再读取——savedSettings 在此之前是内置默认值，
// 模块同步阶段求值会导致用户设置永远不生效（曾恒为 400ms）。
const SPLASH_MS_MIN = 200
const SPLASH_MS_MAX = 5000
const SPLASH_MS_DEFAULT = 400
function clampSplashMs(v: unknown): number {
  return Math.min(SPLASH_MS_MAX, Math.max(SPLASH_MS_MIN, Number(v) || SPLASH_MS_DEFAULT))
}

// 设置驱动的全局快捷键（设置 → 快捷键）在 App 层唯一注册，避免与组件内监听重复派发
let uninstallShortcuts: (() => void) | undefined
let uninstallPageCopy: (() => void) | undefined
/** 工具箱独立窗口的会话存活广播（会话集合变化时通知各独立窗口） */
let uninstallToolboxSync: (() => void) | undefined
onMounted(() => {
  uninstallShortcuts = installGlobalShortcuts()
  uninstallPageCopy = installPageCopy()
  uninstallToolboxSync = startToolboxSessionBroadcast()
  // 浮层探测：原生渲染视图压在画面上时，网页浮层（菜单、模态框）要让它让位，
  // 否则浮层被远端画面盖住、也点不到
  initOverlayWatcher()
  // 原生窗口全屏状态同步：用户用系统手势退出全屏时，标题栏/标签栏要跟着回来
  void initFullscreenWatcher()
})
onBeforeUnmount(() => {
  uninstallShortcuts?.()
  uninstallPageCopy?.()
  uninstallToolboxSync?.()
})

// 启动流程：先注册全局错误上报；然后从后端拉取全节配置快照（localStorage 已下线，
// app_config.json 为唯一真相源）并 hydrate 各 store → 下发日志配置（热生效项立即一致；
// logStoragePath 下次重启生效）→ 加载主机配置。会话不持久化：每次启动都从主机列表开始，
// 不恢复上次打开的标签。
// 交接时机：最短展示与启动任务二者取晚完成后撤掉 splash（docs/splash-design.md §5）；
// 其余启动任务挂起不阻塞交接，3s 后强制放行（业务容错自理，见 §6）——
// 该兜底只截断任务等待，不截断用户配置的最短展示时长
onMounted(async () => {
  initGlobalErrorReporting()
  try {
    await loadAppConfig()
  } catch (e) {
    console.error('loadAppConfig 失败，使用内置默认值:', e)
  }
  // hydrate 完成后启动最短展示计时（本地 IPC 仅数十 ms，对计时起点影响可忽略）
  const minDelay = new Promise(r => setTimeout(r, clampSplashMs(savedSettings.splashDurationMs)))
  const restBoot = (async () => {
    syncLogConfig()
    await loadHosts()

    // 跳板路由表：侧栏徽标与主机表单回填都要用，后台加载不阻塞首屏
    void loadJumpRoutes().catch(e => console.warn('加载跳板路由失败:', e))
    void startExternalLinks()
  })()
  await Promise.all([
    minDelay,
    Promise.race([
      restBoot,
      new Promise(r => setTimeout(r, 3000)),
    ]),
  ])
  ;(window as any).__hideSplash?.()
})
</script>

<template>
  <div class="app" :class="[platformClass, { 'is-fullscreen': isFullscreen }]">
    <TitleBar v-if="appView === 'home'" />
    <!-- 工作台标题栏：远程桌面会话全屏时一起隐藏（画面占满整屏，只剩远端桌面）。
         SSH 等终端会话全屏时保留——它没有悬浮工具条，藏掉标题栏就够不到工具箱了。 -->
    <WbTitleBar v-else v-show="!hideChromeWhenFullscreen" />
    <div class="app-body" :class="{ 'rp-maximized': rightPanelVisible && rightPanelMaximized }">
      <HomeView v-show="appView === 'home'" />
      <Workbench v-if="workbenchMounted" v-show="appView === 'workbench'" />
      <RightPanel v-show="rightPanelVisible" />
      <RightIconRail v-if="rightPanelVisible" />
    </div>

    <!-- 状态栏提升到 App 层横贯全窗：右侧栏/图标栏底部对齐状态栏上沿，不再覆盖状态栏高度带 -->
    <StatusBar v-if="appView === 'workbench'" />

    <NewConnectionModal v-if="showNewConn" />
    <SettingsModal v-if="showSettings" />
    <GroupModal v-if="showGroupModal" />
    <KeysModal />
    <ToolboxModal v-if="showToolbox" />
    <PasswordModal />
    <HostKeyModal />
    <ConfirmModal />
    <PaletteModal v-if="showPalette" />
    <AppToast />
  </div>
</template>
