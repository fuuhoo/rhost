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
  attachDesktop, attachNativeView, backendIds, desktopPointers, desktopRtt,
  desktopScaleMode, detachNativeView, infos, nativeViews, remoteClipboards, sendDesktopInput,
  setRemoteClipboard, surfaces, unattachDesktop, updateNativeView, type DesktopSurface,
} from '../../stores/desktop'
import {
  activeSession, activeSessionId, attachDesktopSession, closeSession, reconnectBackend, sessions,
} from '../../stores/session'
import { toast } from '../../composables/useToast'

/** 会话 id → 画布元素 */
const canvasEls = new Map<string, HTMLCanvasElement>()
/** 会话 id → 离屏画布（远端原生分辨率） */
const offCanvases = new Map<string, HTMLCanvasElement>()
/** 会话 id → 画面映射（CSS 像素：scale = 一个远端像素占多少 CSS 像素，
 *  dx/dy = 画面在画布里的居中偏移） */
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
const activeSize = computed(() => (activeId.value ? remoteSize(activeId.value) : { width: 0, height: 0 }))

/** 远端分辨率：原生渲染时画面帧不再进前端，尺寸从会话信息里取 */
function remoteSize(id: string): { width: number; height: number } {
  const info = infos.get(id)
  if (info && info.width > 0) return { width: info.width, height: info.height }
  const s = surfaces.get(id)
  return { width: s?.width ?? 0, height: s?.height ?? 0 }
}

/** 该会话是否走原生渲染（画面直接画进平台原生子视图） */
function isNative(id: string | null): boolean {
  if (!id) return false
  return nativeViews.get(id)?.native === true
}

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
 * 计算画面映射：CSS 像素下的缩放与居中偏移。
 *
 * 与后端原生渲染用的是同一套算法（适应窗口等比缩放并居中；1:1 时一个远端
 * 像素占 1/dpr 个 CSS 像素），两边的鼠标坐标才对得上。
 */
function computeViewMap(id: string) {
  const canvas = canvasEls.get(id)
  if (!canvas) return null
  const rect = canvas.getBoundingClientRect()
  const size = remoteSize(id)
  if (!size.width || !size.height || rect.width <= 0 || rect.height <= 0) return null
  const dpr = window.devicePixelRatio || 1
  // scale：一个远端像素占多少 CSS 像素
  const scale = desktopScaleMode.value === 'fit'
    ? Math.min(rect.width / size.width, rect.height / size.height)
    : 1 / dpr
  return {
    scale,
    dx: (rect.width - size.width * scale) / 2,
    dy: (rect.height - size.height * scale) / 2,
  }
}

/** 更新并缓存画面映射 */
function updateViewMap(id: string) {
  const map = computeViewMap(id)
  if (map) viewMaps.set(id, map)
  else viewMaps.delete(id)
  return map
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
  // 原生渲染时画面由平台子视图负责，这里不再画
  if (isNative(id)) return
  const off = offCanvas(id, surface.width, surface.height)
  if (!off) return
  const octx = off.getContext('2d')
  if (!octx) return
  // 画面缓冲整幅贴进离屏画布：putImageData 的「脏矩形」重载在不同 WebKit
  // 上语义不一致（有的忽略 dirtyX/dirtyY 而从原点取），会出现局部错位。
  octx.putImageData(surface.image, 0, 0)

  const map = updateViewMap(id)
  if (!map) return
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
  const dw = surface.width * map.scale * dpr
  const dh = surface.height * map.scale * dpr
  const dx = map.dx * dpr
  const dy = map.dy * dpr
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
  const map = viewMaps.get(id) ?? updateViewMap(id)
  if (!canvas || !map || map.scale <= 0) return { x: 0, y: 0 }
  const rect = canvas.getBoundingClientRect()
  const size = remoteSize(id)
  const cx = ev.clientX - rect.left
  const cy = ev.clientY - rect.top
  const maxX = Math.max(0, size.width - 1)
  const maxY = Math.max(0, size.height - 1)
  return {
    x: Math.max(0, Math.min(maxX, Math.round((cx - map.dx) / map.scale))),
    y: Math.max(0, Math.min(maxY, Math.round((cy - map.dy) / map.scale))),
  }
}

/* ============================================================
 *  输入
 * ============================================================ */
function onKeyDown(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (!paneVisible()) return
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
  if (!paneVisible()) return
  ev.preventDefault()
  if (composing || ev.isComposing || ev.key === 'Process') return
  heldKeys.delete(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: false })
}

/* ============================================================
 *  原生渲染下的键盘兜底
 *
 *  原生视图铺在画布上，鼠标事件被平台层吃掉，画布收不到 mousedown，
 *  IME 输入框因此永远拿不到焦点，按键就无处可去。窗口层面再兜一层：
 *  焦点不在 IME 框、也不在别的输入框时，把按键照常转发给远端。
 * ============================================================ */
/** 面板当前是否可见（切到别的页签时 v-show 隐藏，此时不该往远端发键） */
function paneVisible() {
  const el = wrapEl.value
  if (!el) return false
  const probe = el as HTMLElement & { checkVisibility?: () => boolean }
  if (typeof probe.checkVisibility === 'function') return probe.checkVisibility()
  return el.offsetParent !== null
}

/** 事件目标是否是用户正在输入的控件（这些按键不能发给远端） */
function isUserTyping(el: EventTarget | null) {
  if (!(el instanceof HTMLElement)) return false
  const tag = el.tagName
  return tag === 'INPUT' || tag === 'TEXTAREA' || el.isContentEditable
}

function onWindowKeyDown(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (!paneVisible()) return
  if (ev.target === imeEl.value) return // IME 框自己有处理，避免重复发
  if (isUserTyping(ev.target)) return // 用户在别的输入框里打字
  if (ev.metaKey || ev.ctrlKey || ev.altKey) return // 留给应用快捷键
  if (composing || ev.isComposing || ev.key === 'Process') return
  heldKeys.set(ev.code, ev.key)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: true })
}

function onWindowKeyUp(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (!paneVisible()) return
  if (ev.target === imeEl.value) return
  if (isUserTyping(ev.target)) return
  if (ev.metaKey || ev.ctrlKey || ev.altKey) return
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
  // 原生层已经吃掉滚轮（macOS）时前端不再重复发；
  // Windows 的滚轮只发给焦点窗口，原生子视图收不到，仍由前端补发
  const native = nativeViews.get(id)
  if (native?.native && native.nativeWheel) return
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
  updateViewMap(id)
  void syncNativeView(id)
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
 *  原生渲染视图：画面直接画进平台原生子视图
 * ============================================================ */
/** 原生渲染挂载失败过的会话：不再重试，走画布渲染 */
const nativeFailed = new Set<string>()

/** 画布在视口里的矩形（CSS 像素） */
function canvasRect(id: string) {
  const canvas = canvasEls.get(id)
  if (!canvas) return null
  const r = canvas.getBoundingClientRect()
  return { x: r.left, y: r.top, width: r.width, height: r.height }
}

/** 挂上或更新原生渲染视图 */
async function syncNativeView(id: string) {
  if (nativeFailed.has(id)) return
  const rect = canvasRect(id)
  if (!rect || rect.width <= 0 || rect.height <= 0) return
  const dpr = window.devicePixelRatio || 1
  const mode = desktopScaleMode.value === 'actual' ? 'actual' : 'fit'
  if (isNative(id)) {
    await updateNativeView(id, rect, dpr, mode)
    // 原生视图吃掉了画布上的鼠标，IME 框自己拿不到焦点：显式给一次
    if (id === activeId.value) {
      focusIme()
    }
    return
  }
  const ok = await attachNativeView(id, rect, dpr, mode)
  if (!ok) {
    nativeFailed.add(id)
    return
  }
  // 原生视图吃掉了画布上的鼠标，IME 框自己拿不到焦点：显式给一次
  if (id === activeId.value) {
    focusIme()
  }
}

/** 把焦点交给 IME 输入框（中文组合输入靠它） */
function focusIme() {
  if (!activeId.value || !paneVisible()) return
  imeEl.value?.focus()
}

/**
 * IME 框失焦时把焦点要回来。
 *
 * 原生渲染下点画面拿不回焦点，点工具条按钮也会把焦点带走，中文输入就废了。
 * 面板可见且会话还在时，焦点回到 IME 框；用户切去别的输入框则不抢。
 */
function onImeFocusOut(ev: FocusEvent) {
  if (!paneVisible()) return
  if (!activeId.value) return
  if (isUserTyping(ev.relatedTarget)) return
  requestAnimationFrame(() => {
    if (paneVisible() && activeId.value) imeEl.value?.focus()
  })
}

/** 摘下某会话的原生渲染视图 */
async function dropNativeView(id: string) {
  nativeFailed.delete(id)
  if (nativeViews.get(id)) await detachNativeView(id)
}

/* ============================================================
 *  生命周期
 * ============================================================ */
onMounted(() => {
  window.addEventListener('blur', onWindowBlur)
  window.addEventListener('keydown', onWindowKeyDown)
  window.addEventListener('keyup', onWindowKeyUp)
  // 面板为每个桌面会话登记 sink，并发起连接（与 TerminalPane 同职责）
  for (const s of desktopSessions.value) {
    attachDesktop(s.id, sink(s.id))
    attachDesktopSession(s.id)
  }
  // 面板尺寸变化 → 重画（适应窗口模式）+ 同步原生视图的位置
  resizeObs = new ResizeObserver(() => {
    for (const s of desktopSessions.value) {
      updateViewMap(s.id)
      const surf = surfaces.get(s.id)
      if (surf) paint(s.id, surf)
    }
    const id = activeId.value
    if (id) void syncNativeView(id)
    requestFollowSize()
  })
  if (wrapEl.value) resizeObs.observe(wrapEl.value)
})

onUnmounted(() => {
  window.removeEventListener('blur', onWindowBlur)
  window.removeEventListener('keydown', onWindowKeyDown)
  window.removeEventListener('keyup', onWindowKeyUp)
  releaseHeldKeys()
  resizeObs?.disconnect()
  resizeObs = null
  for (const s of desktopSessions.value) {
    unattachDesktop(s.id)
    void detachNativeView(s.id)
  }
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
  // 切走的会话摘下原生视图（原生视图挂在窗口上，不能留着盖住别的页面）
  for (const s of desktopSessions.value) {
    if (s.id !== id) void dropNativeView(s.id)
  }
  if (!id) return
  requestAnimationFrame(() => {
    updateViewMap(id)
    const s = surfaces.get(id)
    if (s) paint(id, s)
    canvasEls.get(id)?.focus()
    void syncNativeView(id)
    requestFollowSize()
  })
})

// 后端会话就绪（拿到 backendId）后挂原生视图
watch(
  () => (activeId.value ? backendIds.get(activeId.value) : undefined),
  backendId => {
    const id = activeId.value
    if (!id || !backendId) return
    void syncNativeView(id)
  },
)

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
    <!-- 工具条：独立一行，不压画面（原生渲染视图盖在画面上，会挡住浮在画面上的控件） -->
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
        @focusout="onImeFocusOut"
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
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 6px 10px;
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
  background: rgba(20, 24, 32, 0.82);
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
