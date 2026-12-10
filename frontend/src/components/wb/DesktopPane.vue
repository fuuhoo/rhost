<script setup lang="ts">
/**
 * 远程桌面面板：每个桌面会话一个画布。
 *
 * 数据流：后端帧（0x0B 脏矩形）→ stores/desktop.ts 解码进 ImageData
 *         → 本面板按缩放模式贴到画布
 * 输入流：画布上的键鼠事件 → stores/desktop.ts → 后端 → 远端
 */
import { invoke } from '@tauri-apps/api/core'
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import {
  attachDesktop, backendIds, desktopPointers, desktopRtt,
  desktopScaleMode, infos, remoteClipboards, sendDesktopInput, setRemoteClipboard,
  surfaces, unattachDesktop, type DesktopSurface,
} from '../../stores/desktop'
import {
  activeSession, activeSessionId, attachDesktopSession, closeSession, reconnectBackend, sessions,
} from '../../stores/session'
import { toast } from '../../composables/useToast'

/** 会话 id → 画布元素 */
const canvasEls = new Map<string, HTMLCanvasElement>()
/** 会话 id → 离屏画布（远端原生分辨率） */
const offCanvases = new Map<string, HTMLCanvasElement>()
/** 会话 id → 上屏后的缩放与偏移（鼠标坐标反算用） */
const viewMaps = new Map<string, { scale: number; dx: number; dy: number }>()
/** 会话 id → 当前按下的鼠标键位掩码 */
const buttonMasks = new Map<string, number>()
/** 会话 id → 已排队待重绘（rAF 合帧） */
const paintPending = new Set<string>()

const wrapEl = ref<HTMLElement | null>(null)
let resizeObs: ResizeObserver | null = null

/** 桌面会话（connType 为 vnc/rdp） */
const desktopSessions = computed(() => sessions.value.filter(s => s.host.connType === 'vnc' || s.host.connType === 'rdp'))
const activeId = computed(() => {
  const id = activeSessionId.value
  return id && desktopSessions.value.some(s => s.id === id) ? id : null
})

/** 当前会话的信息与画面尺寸 */
const activeInfo = computed(() => (activeId.value ? infos.get(activeId.value) ?? null : null))
const activeSize = computed(() => {
  const id = activeId.value
  if (!id) return { width: 0, height: 0 }
  const s = surfaces.get(id)
  return { width: s?.width ?? 0, height: s?.height ?? 0 }
})

/** 远端剪贴板文本 */
const remoteClip = computed(() => (activeId.value ? remoteClipboards.get(activeId.value) ?? '' : ''))
/** 链路延迟（RDP 服务端自报）；主机没开「显示 RTT」时不显示 */
const rttText = computed(() => {
  const id = activeId.value
  if (!id) return ''
  const host = activeSession.value?.host
  if (!host?.rdpRtt) return ''
  const ms = desktopRtt.get(id)
  return ms == null ? '' : `${ms} ms`
})
/** 剪贴板同步开关（默认关：VNC 传统认证下同步等于把本地文本交给远端） */
const clipSync = ref(false)

/** 活动桌面会话是否已断开（断开后画面是冻结的最后一帧，不能当作实时画面） */
const activeOffline = computed(() => {
  const s = activeSession.value
  if (!s) return false
  return s.state === 'offline' || s.state === 'idle'
})

/** 断开后清空画布：否则留下一帧冻结画面，看着像还在连着 */
watch(activeOffline, off => {
  if (!off) return
  const id = activeId.value
  if (!id) return
  const canvas = canvasEls.get(id)
  if (!canvas) return
  const ctx = canvas.getContext('2d')
  if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height)
})

function setCanvasEl(id: string, el: Element | null) {
  if (el) {
    canvasEls.set(id, el as HTMLCanvasElement)
  } else {
    canvasEls.delete(id)
  }
}

/** 取会话的离屏画布（远端原生分辨率）；尺寸变化时重建 */
function offCanvas(id: string, w: number, h: number): HTMLCanvasElement | null {
  if (w <= 0 || h <= 0) return null
  let c = offCanvases.get(id)
  if (!c || c.width !== w || c.height !== h) {
    c = document.createElement('canvas')
    c.width = w
    c.height = h
    offCanvases.set(id, c)
  }
  return c
}

/**
 * 重画某个会话的画面。
 *
 * 一次动画帧只画一次（见 schedulePaint），但每次都是整幅贴：脏矩形上屏要把
 * 远端坐标换算过当前的缩放与居中偏移，画布尺寸或缩放模式在「收帧」和「上屏」
 * 之间变过一次，那些矩形就会贴到错位的地方、留下没刷到的旧区域。整幅贴只是一
 * 趟 GPU 拷贝，代价远小于这类漏刷。
 */
function paint(id: string, surface: DesktopSurface) {
  const canvas = canvasEls.get(id)
  if (!canvas || !surface.image) return
  const off = offCanvas(id, surface.width, surface.height)
  if (!off) return
  const octx = off.getContext('2d')
  if (!octx) return
  // 画面缓冲整幅贴进离屏画布：putImageData 的「脏矩形」重载在不同 WebKit
  // 上语义不一致（有的忽略 dirtyX/dirtyY 而从原点取），会出现局部错位。
  octx.putImageData(surface.image, 0, 0)

  const dpr = window.devicePixelRatio || 1
  const rect = canvas.getBoundingClientRect()
  const cw = Math.max(1, Math.round(rect.width * dpr))
  const ch = Math.max(1, Math.round(rect.height * dpr))
  if (canvas.width !== cw || canvas.height !== ch) {
    canvas.width = cw
    canvas.height = ch
  }
  const ctx = canvas.getContext('2d')
  if (!ctx) return
  ctx.imageSmoothingEnabled = desktopScaleMode.value === 'fit'
  // 适应窗口：等比缩放并居中；1:1：原始像素
  const scale = desktopScaleMode.value === 'fit'
    ? Math.min(cw / surface.width, ch / surface.height)
    : dpr
  const dw = surface.width * scale
  const dh = surface.height * scale
  const dx = (cw - dw) / 2
  const dy = (ch - dh) / 2
  viewMaps.set(id, { scale, dx, dy })
  ctx.clearRect(0, 0, cw, ch)
  ctx.drawImage(off, 0, 0, surface.width, surface.height, dx, dy, dw, dh)
}

/**
 * 排队重绘：一次动画帧只画一次。
 *
 * 远端建连后会连着送来几百帧 64×64 的小块，逐帧整屏拷贝会把主线程打满，
 * 画面反而追不上。按 rAF 合帧后，每个动画帧最多重绘一次，永远画的是最新画面。
 */
function schedulePaint(id: string) {
  if (paintPending.has(id)) return
  paintPending.add(id)
  requestAnimationFrame(() => {
    paintPending.delete(id)
    const s = surfaces.get(id)
    if (s) paint(id, s)
  })
}

/** 帧 sink：解码后的画面交给渲染 */
function sink(id: string) {
  return (_info: unknown, _surface: DesktopSurface) => {
    schedulePaint(id)
  }
}

/** 客户端坐标 → 远端像素 */
function toRemote(id: string, ev: { clientX: number; clientY: number }): { x: number; y: number } {
  const canvas = canvasEls.get(id)
  const map = viewMaps.get(id)
  if (!canvas || !map || map.scale <= 0) return { x: 0, y: 0 }
  const rect = canvas.getBoundingClientRect()
  const dpr = window.devicePixelRatio || 1
  const px = (ev.clientX - rect.left) * dpr
  const py = (ev.clientY - rect.top) * dpr
  return {
    x: Math.max(0, Math.min(65535, Math.round((px - map.dx) / map.scale))),
    y: Math.max(0, Math.min(65535, Math.round((py - map.dy) / map.scale))),
  }
}

/* ============================================================
 *  输入
 * ============================================================ */
function onKeyDown(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  // 浏览器默认行为会吃掉这些键（Tab 切焦点、F5 刷新、⌘R 刷新等）
  ev.preventDefault()
  // 输入法组合中：字符由 compositionend 统一发，这里不重发按键
  if (composing || ev.isComposing || ev.key === 'Process') return
  heldKeys.set(ev.code, ev.key)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: true })
}

function onKeyUp(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  ev.preventDefault()
  if (composing || ev.isComposing || ev.key === 'Process') return
  heldKeys.delete(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: false })
}

function onMouseMove(ev: MouseEvent) {
  const id = activeId.value
  if (!id) return
  const { x, y } = toRemote(id, ev)
  const buttons = buttonMasks.get(id) ?? 0
  void sendDesktopInput(id, { type: 'pointer', x, y, buttons })
}

function onMouseDown(ev: MouseEvent) {
  const id = activeId.value
  if (!id) return
  ev.preventDefault()
  // 焦点给 IME 输入框：按键与输入法组合都从这里走
  imeEl.value?.focus()
  const { x, y } = toRemote(id, ev)
  let mask = buttonMasks.get(id) ?? 0
  if (ev.button === 0) mask |= 1
  else if (ev.button === 1) mask |= 2
  else if (ev.button === 2) mask |= 4
  buttonMasks.set(id, mask)
  void sendDesktopInput(id, { type: 'pointer', x, y, buttons: mask })
}

function onMouseUp(ev: MouseEvent) {
  const id = activeId.value
  if (!id) return
  ev.preventDefault()
  const { x, y } = toRemote(id, ev)
  let mask = buttonMasks.get(id) ?? 0
  if (ev.button === 0) mask &= ~1
  else if (ev.button === 1) mask &= ~2
  else if (ev.button === 2) mask &= ~4
  buttonMasks.set(id, mask)
  void sendDesktopInput(id, { type: 'pointer', x, y, buttons: mask })
}

function onWheel(ev: WheelEvent) {
  const id = activeId.value
  if (!id) return
  ev.preventDefault()
  const { x, y } = toRemote(id, ev)
  void sendDesktopInput(id, {
    type: 'wheel',
    x,
    y,
    dx: ev.deltaX > 0 ? 1 : ev.deltaX < 0 ? -1 : 0,
    dy: ev.deltaY > 0 ? 1 : ev.deltaY < 0 ? -1 : 0,
  })
}

function onContextMenu(ev: MouseEvent) {
  // 远端右键由鼠标事件带按钮位表达，本地菜单不弹
  ev.preventDefault()
  // macOS 上右键会把画布当成对象选中（选区恰好覆盖整个画布），
  // WebKit 给选区铺一层半透明蓝，画面看着就整片发蓝；mousedown 的
  // preventDefault 拦不住这种选区，只能在 contextmenu 里直接清掉。
  window.getSelection()?.removeAllRanges()
}

/* ============================================================
 *  工具条
 * ============================================================ */
function toggleScale() {
  desktopScaleMode.value = desktopScaleMode.value === 'fit' ? 'actual' : 'fit'
  const id = activeId.value
  if (!id) return
  const s = surfaces.get(id)
  if (s) paint(id, s)
}

async function toggleClipSync() {
  clipSync.value = !clipSync.value
  if (clipSync.value) {
    // 打开同步：把远端剪贴板送回本地
    const text = remoteClip.value
    if (text) {
      try {
        const { writeText } = await import('@tauri-apps/plugin-clipboard-manager')
        await writeText(text)
        toast('已把远端剪贴板复制到本机', 'ok', 2000)
      } catch {
        toast('复制远端剪贴板失败', 'err', 2000)
      }
    }
  }
}

/** 把本机剪贴板送到远端 */
async function pushClipboard() {
  const id = activeId.value
  if (!id) return
  try {
    const { readText } = await import('@tauri-apps/plugin-clipboard-manager')
    const text = await readText()
    if (!text) return
    await setRemoteClipboard(id, text)
    toast('本机剪贴板已送到远端', 'ok', 2000)
  } catch {
    toast('读取本机剪贴板失败', 'err', 2000)
  }
}

async function toggleFullscreen() {
  const el = wrapEl.value
  if (!el) return
  try {
    if (document.fullscreenElement) {
      await document.exitFullscreen()
      return
    }
    await el.requestFullscreen()
    // 全屏铺多屏：把本机显示器布局发给远端（服务端按 RDPEDISP 铺开）
    await spreadToAllDisplays()
  } catch {
    toast('无法进入全屏', 'err', 2000)
  }
}

/** 把远端桌面铺到本机所有显示器（仅 RDP 且主机开启该选项） */
async function spreadToAllDisplays() {
  const host = activeSession.value?.host
  if (!host?.rdpAllMonitors) return
  if (host.connType !== 'rdp') return
  const backendId = backendIds.get(activeId.value ?? '')
  if (!backendId) return
  try {
    const displays = await invoke<LocalDisplay[]>('list_displays')
    if (!displays.length) return
    await invoke('desktop_set_monitors', { backendId, displays })
  } catch (e) {
    console.warn('设置远端显示器布局失败:', e)
  }
}

/** 本机显示器（逻辑坐标，逻辑像素=点） */
interface LocalDisplay {
  x: number
  y: number
  width: number
  height: number
  scale: number
  primary: boolean
}

/** 画布光标：远端指针形状（服务端自绘的形状优先，隐藏时用 none） */
const canvasCursor = computed(() => {
  const id = activeId.value
  if (!id) return 'crosshair'
  const p = desktopPointers.get(id)
  if (!p) return 'crosshair'
  if (p.kind === 1) return 'none'
  if (p.kind === 2 && p.pixels && p.width > 0 && p.height > 0) {
    // RGBA 位图 → data URL（画到临时画布导出 PNG）
    const c = document.createElement('canvas')
    c.width = p.width
    c.height = p.height
    const ctx = c.getContext('2d')
    if (ctx) {
      const img = new ImageData(p.width, p.height)
      img.data.set(p.pixels)
      ctx.putImageData(img, 0, 0)
      return `url(${c.toDataURL()}) ${p.hotspotX} ${p.hotspotY}, crosshair`
    }
  }
  return 'crosshair'
})

/* ============================================================
 *  中文输入法：画布旁挂一个透明输入框接收 IME 组合
 *  （画布不是输入框，浏览器无法在其中做 IME 组合）
 * ============================================================ */
const imeEl = ref<HTMLInputElement | null>(null)
/** IME 组合中的文本（组合期间不发给远端，结束时一次发） */
let composing = false
/** 当前按住的键（物理键 code → 产生的字符 key）：
 *  失焦时要在远端把它们松开，否则修饰键会卡住（motty 的同名行为）。
 *  松开事件要带同一个 key：后端按 key 查 keysym，抬起必须用同一个键值。 */
const heldKeys = new Map<string, string>()

/** 释放远端仍按住的键：窗口失焦、面板卸载时调用 */
function releaseHeldKeys() {
  if (heldKeys.size === 0) return
  const id = activeId.value
  const keys = [...heldKeys.entries()]
  heldKeys.clear()
  if (!id) return
  for (const [code, key] of keys) {
    void sendDesktopInput(id, { type: 'key', code, key, down: false })
  }
}

function onWindowBlur() {
  releaseHeldKeys()
}

function onCompositionStart() {
  composing = true
}

function onCompositionEnd(e: CompositionEvent) {
  composing = false
  const id = activeId.value
  const text = e.data ?? ''
  if (id && text) void sendDesktopInput(id, { type: 'text', text })
}

/* ============================================================
 *  远端分辨率跟随（display control，仅 RDP）
 * ============================================================ */
/** 面板尺寸变化 → 请求远端改成同样大小（远端像素） */
function requestFollowSize() {
  const id = activeId.value
  if (!id) return
  const host = activeSession.value?.host
  if (!host?.rdpFollowSize || host.connType !== 'rdp') return
  const backendId = backendIds.get(id)
  if (!backendId) return
  const canvas = canvasEls.get(id)
  if (!canvas) return
  // 画布显示尺寸 → 远端像素（1:1 时一像素对一像素）
  const rect = canvas.getBoundingClientRect()
  const dpr = window.devicePixelRatio || 1
  const w = Math.max(64, Math.round(rect.width * dpr))
  const h = Math.max(64, Math.round(rect.height * dpr))
  void invoke('desktop_resize', {
    backendId,
    width: Math.min(8192, w),
    height: Math.min(8192, h),
    scaleFactor: host.rdpScale === 'match' ? Math.round(dpr * 100) : 100,
  }).catch(() => {
    // 服务端不支持显示控制通道时静默忽略
  })
}

/* ============================================================
 *  生命周期
 * ============================================================ */
onMounted(() => {
  window.addEventListener('blur', onWindowBlur)
  // 面板为每个桌面会话登记 sink，并发起连接（与 TerminalPane 同职责）
  for (const s of desktopSessions.value) {
    attachDesktop(s.id, sink(s.id))
    attachDesktopSession(s.id)
  }
  // 面板尺寸变化 → 重画（适应窗口模式）
  resizeObs = new ResizeObserver(() => {
    for (const s of desktopSessions.value) {
      const surf = surfaces.get(s.id)
      if (surf) paint(s.id, surf)
    }
    requestFollowSize()
  })
  if (wrapEl.value) resizeObs.observe(wrapEl.value)
})

onUnmounted(() => {
  window.removeEventListener('blur', onWindowBlur)
  releaseHeldKeys()
  resizeObs?.disconnect()
  resizeObs = null
  for (const s of desktopSessions.value) unattachDesktop(s.id)
})

// 新出现的桌面会话（后打开的主机）补登记 sink 并发起连接
watch(desktopSessions, list => {
  for (const s of list) {
    attachDesktop(s.id, sink(s.id))
    attachDesktopSession(s.id)
  }
})

// 切换会话后，把当前画面补画一次（画布此前是隐藏的，尺寸为 0）
watch(activeId, id => {
  if (!id) return
  requestAnimationFrame(() => {
    const s = surfaces.get(id)
    if (s) paint(id, s)
    canvasEls.get(id)?.focus()
    requestFollowSize()
  })
})

/**
 * 断开连接：断开后端并把这一页（标签）关掉。
 *
 * 走会话 store 的 closeSession——此前这里只调 `closeDesktop`，会话状态仍是
 * online：标签页看着还连着，画面也停在最后一帧，页面并没有真正关掉。
 */
function disconnect(id: string) {
  closeSession(id)
}

/** 重新连接断开的桌面会话 */
function reconnect() {
  const id = activeId.value
  if (!id) return
  void reconnectBackend(id)
}
</script>

<template>
  <div ref="wrapEl" class="desktop-wrap" :class="{ 'has-sessions': desktopSessions.length > 0 }">
    <!-- 工具条：浮在画面上方，不遮挡远端自身面板（贴顶排布） -->
    <div v-if="activeId" class="dt-tools">
      <span class="dt-proto">{{ activeInfo?.protocol ?? '桌面' }}</span>
      <span class="dt-size">{{ activeSize.width }}×{{ activeSize.height }}</span>
      <span v-if="rttText" class="dt-rtt" title="服务端自报的网络往返延迟">{{ rttText }}</span>
      <span v-if="activeInfo && !activeInfo.encrypted" class="dt-warn" title="该连接未加密，建议改用 SSH 隧道">
        未加密
      </span>
      <button :title="desktopScaleMode === 'fit' ? '切换为 1:1' : '切换为适应窗口'" @click="toggleScale">
        {{ desktopScaleMode === 'fit' ? '适应' : '1:1' }}
      </button>
      <button title="全屏" @click="toggleFullscreen">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round">
          <path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5" />
        </svg>
      </button>
      <button :class="{ on: clipSync }" title="把远端剪贴板复制到本机" @click="toggleClipSync">剪贴板</button>
      <button title="把本机剪贴板送到远端" @click="pushClipboard">送出</button>
      <button class="danger" title="断开连接" @click="disconnect(activeId)">断开</button>
    </div>

    <!-- 画面：每会话一个画布，v-show 保持实例存活 -->
    <div class="dt-stage">
      <canvas
        v-for="s in desktopSessions"
        :key="s.id"
        v-show="s.id === activeSessionId"
        :ref="el => setCanvasEl(s.id, el as Element | null)"
        class="dt-canvas"
        :style="{ cursor: canvasCursor }"
        tabindex="0"
        @mousemove="onMouseMove"
        @mousedown="onMouseDown"
        @mouseup="onMouseUp"
        @wheel="onWheel"
        @contextmenu="onContextMenu"
      ></canvas>
      <!-- 中文输入法：透明输入框接收 IME 组合（画布本身不是输入框） -->
      <input
        v-if="activeId"
        ref="imeEl"
        class="dt-ime"
        :value="''"
        autocomplete="off"
        autocapitalize="off"
        autocorrect="off"
        spellcheck="false"
        @keydown="onKeyDown"
        @keyup="onKeyUp"
        @compositionstart="onCompositionStart"
        @compositionend="onCompositionEnd"
      >
      <div v-if="!desktopSessions.length" class="dt-empty">
        <p class="dt-empty-title">没有远程桌面会话</p>
        <p class="dt-empty-hint">在主机列表里新建一台 VNC / RDP 主机即可。</p>
      </div>
      <div v-if="activeOffline" class="dt-offline">
        <p class="dt-offline-title">会话已断开</p>
        <p class="dt-offline-hint">{{ activeSession?.disconnectReason || '远程桌面连接已结束' }}</p>
        <button class="dt-offline-btn" @click="reconnect">重新连接</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.desktop-wrap {
  position: relative;
  display: flex;
  flex-direction: column;
  width: 100%;
  height: 100%;
  min-height: 0;
  background: #0f1115;
}

.dt-tools {
  position: absolute;
  top: 8px;
  left: 50%;
  transform: translateX(-50%);
  z-index: 3;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 4px 8px;
  border-radius: 8px;
  background: rgba(20, 24, 32, 0.82);
  border: 1px solid rgba(255, 255, 255, 0.12);
  color: #d8dee9;
  font-size: 12px;
}

.dt-tools button {
  height: 22px;
  padding: 0 8px;
  white-space: nowrap;
  border-radius: 6px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: rgba(255, 255, 255, 0.06);
  color: inherit;
  font-size: 12px;
  cursor: pointer;
}

.dt-tools button:hover {
  background: rgba(255, 255, 255, 0.14);
}

.dt-tools button.on {
  border-color: #2f9e6e;
  color: #7ee2ac;
}

.dt-tools button.danger:hover {
  border-color: #d9534f;
  color: #ff9d9a;
}

.dt-proto {
  font-weight: 600;
  white-space: nowrap;
}

.dt-size {
  color: #9aa4b2;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.dt-warn {
  color: #e6b422;
  white-space: nowrap;
}

.dt-stage {
  position: relative;
  flex: 1;
  min-height: 0;
}

.dt-canvas {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  display: block;
  outline: none;
  cursor: crosshair;
  /* 画布是替换元素：右键会被当成对象整个选中，铺一层半透明蓝 */
  user-select: none;
  -webkit-user-select: none;
}

/* IME 输入框：透明但可聚焦（承接输入法组合与按键） */
.dt-ime{
  position:absolute;
  top:0;left:0;
  width:1px;height:1px;
  padding:0;border:0;outline:none;
  opacity:0;
  background:transparent;color:transparent;
  z-index:2;
}
.dt-rtt{
  color:var(--muted-2);
  font-variant-numeric:tabular-nums;
  white-space:nowrap;
}
.dt-empty {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 6px;
  color: #9aa4b2;
}

.dt-empty-title {
  margin: 0;
  font-size: 14px;
  color: #d8dee9;
}

.dt-empty-hint {
  margin: 0;
  font-size: 12px;
}

.dt-offline {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 6px;
  color: #9aa4b2;
  background: rgba(15, 17, 21, 0.6);
}

.dt-offline-title {
  margin: 0;
  font-size: 14px;
  color: #d8dee9;
}

.dt-offline-hint {
  margin: 0;
  font-size: 12px;
  max-width: 60%;
  text-align: center;
}

.dt-offline-btn {
  height: 26px;
  padding: 0 12px;
  margin-top: 4px;
  border-radius: 6px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: rgba(255, 255, 255, 0.08);
  color: #d8dee9;
  font-size: 12px;
  cursor: pointer;
}

.dt-offline-btn:hover {
  background: rgba(255, 255, 255, 0.16);
}
</style>
