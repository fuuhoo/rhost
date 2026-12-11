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
  activeSession, activeSessionId, attachDesktopSession, closeSession, desktopFullscreen,
  desktopWindowFullscreen, reconnectBackend, sessions, setDesktopFullscreen,
  setDesktopWindowFullscreen,
} from '../../stores/session'
import { toast } from '../../composables/useToast'
import { report } from '../../stores/applog'
import { detectPlatform } from '../../lib/tauri'

/** 会话 id → 画布元素 */
const canvasEls = new Map<string, HTMLCanvasElement>()
/** 会话 id → 画面映射（CSS 像素：scale = 一个远端像素占多少 CSS 像素，
 *  dx/dy = 画面在容器里的居中偏移，rect = 容器在视口里的位置） */
const viewMaps = new Map<string, { scale: number; dx: number; dy: number; rect: { left: number; top: number } }>()
/** 会话 id → 当前按下的鼠标键位掩码 */
const buttonMasks = new Map<string, number>()
/** 会话 id → 已排队待重绘（rAF 合帧） */
const paintPending = new Set<string>()

/**
 * 上屏侧吞吐统计（每 5 秒上报一次）。
 *
 * 与 `stores/desktop.ts` 的收帧统计对照：
 * 收帧 fps 高而上屏 fps 低 → 卡在解码/贴图；两边都低 → 卡在后端或 IPC。
 */
const paintStats = new Map<string, { frames: number; rects: number; ms: number; at: number }>()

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

/** 适应窗口时的最大放大倍数（对标 motty 的 `desktopMaxScale = 4`） */
const MAX_SCALE = 4

/**
 * 计算画面映射：CSS 像素下的缩放与居中偏移。
 *
 * 基准是**容器**（.dt-stage）的尺寸，不是画布自身的尺寸：画布的 CSS 尺寸
 * 由这里算出来（适应窗口等比缩放并居中；1:1 时一个远端像素占 1/dpr 个
 * CSS 像素）。若拿画布自己的尺寸当基准，就会出现「画布多大 → 画面多大」
 * 的循环，画面会被撑成 1:1 并裁掉右侧。
 *
 * 与后端原生渲染用的是同一套算法，两边的鼠标坐标才对得上。
 *
 * 缩放规则对标 motty `internal/workbench/desktop.go` 的 `place()`：
 * - 适应窗口：`min(可用宽/画面宽, 可用高/画面高, 4)`，放大不超过 4 倍；
 * - 1:1：一个远端像素占 1/dpr 个 CSS 像素，并把画面原点对齐到设备像素网格，
 *   免得画面在非整数倍缩放下出现半像素的模糊边。
 */
function computeViewMap(id: string) {
  const canvas = canvasEls.get(id)
  if (!canvas) return null
  // 画布的父容器就是画面区（.dt-stage）
  const stage = canvas.parentElement ?? canvas
  const rect = stage.getBoundingClientRect()
  const size = remoteSize(id)
  if (!size.width || !size.height || rect.width <= 0 || rect.height <= 0) return null
  const dpr = window.devicePixelRatio || 1
  const oneToOne = desktopScaleMode.value !== 'fit'
  // scale：一个远端像素占多少 CSS 像素
  const scale = oneToOne
    ? 1 / dpr
    : Math.min(rect.width / size.width, rect.height / size.height, MAX_SCALE)
  let dx = (rect.width - size.width * scale) / 2
  let dy = (rect.height - size.height * scale) / 2
  if (oneToOne && dpr > 0) {
    // 1:1 时把原点对齐到设备像素网格（motty place() 的 snap）
    dx = Math.round(dx * dpr) / dpr
    dy = Math.round(dy * dpr) / dpr
  }
  return {
    scale,
    dx,
    dy,
    /** 容器在视口里的位置（鼠标坐标换算用） */
    rect: { left: rect.left, top: rect.top },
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
 * 按「适应窗口」摆好画布：CSS 尺寸与位置由映射算出并内联到元素上。
 *
 * 画布的**后备存储固定为远端原生分辨率**，缩放交给浏览器合成器。这样：
 * - 后备存储不会被缩成 1×1（放大后是一片马赛克）；
 * - 画面永远完整落在容器里，不会 1:1 超出被裁掉；
 * - 原生渲染视图贴着画布摆，两条渲染路径的位置完全一致。
 *
 * 画布兜底与原生渲染都要用到，所以单独抽出来（原生渲染时帧不再进前端，
 * 收帧的回调不会被触发，尺寸只能靠这里算）。
 */
function layoutCanvas(id: string) {
  const canvas = canvasEls.get(id)
  if (!canvas) return null
  const map = updateViewMap(id)
  if (!map) return null
  const size = remoteSize(id)
  if (!size.width || !size.height) return null
  const dw = Math.max(1, Math.round(size.width * map.scale))
  const dh = Math.max(1, Math.round(size.height * map.scale))
  canvas.style.width = `${dw}px`
  canvas.style.height = `${dh}px`
  canvas.style.left = `${Math.round(map.dx)}px`
  canvas.style.top = `${Math.round(map.dy)}px`
  return map
}

/**
 * 重画某个会话的画面。
 *
 * 一次动画帧只画一次（见 schedulePaint）。
 *
 * 上屏只贴「变化的那几块」：整幅 putImageData 每帧要拷 1800×1140×4 ≈ 8MB，
 * 画面一变就是几十帧/秒，WebView 主线程被内存拷贝拖死——这正是「不跟手」的主因。
 * 缩放交给浏览器合成器（画布后备存储是远端原生分辨率，CSS 尺寸按适应窗口算）。
 *
 * 呈现模型对标 motty：画面缓冲常驻，脏块列表由后端合并好送上来，
 * 前端按显示刷新率（一次 rAF = 一帧）把脏块贴到画布上。
 */
function paint(id: string, surface: DesktopSurface) {
  const canvas = canvasEls.get(id)
  if (!canvas || !surface.image) return
  if (!layoutCanvas(id)) return
  // 原生渲染时画面由平台子视图负责，这里不再画
  if (isNative(id)) return

  // 后备存储 = 远端原生分辨率（固定，不随容器变化）
  const resized = canvas.width !== surface.width || canvas.height !== surface.height
  if (canvas.width !== surface.width) canvas.width = surface.width
  if (canvas.height !== surface.height) canvas.height = surface.height

  const ctx = canvas.getContext('2d')
  if (!ctx) return
  const paintStart = performance.now()
  const rectCount = surface.dirty.length
  // 尺寸变了（远端换了分辨率）：整幅重画一次
  if (resized || !surface.dirty.length) {
    ctx.putImageData(surface.image, 0, 0)
  } else {
    // 只贴变化块：putImageData 的脏矩形重载（源矩形与落点相同）
    for (const r of surface.dirty) {
      if (r.w <= 0 || r.h <= 0) continue
      if (r.x + r.w > surface.width || r.y + r.h > surface.height) continue
      ctx.putImageData(surface.image, r.x, r.y, r.x, r.y, r.w, r.h)
    }
  }
  surface.dirty.length = 0
  reportPaintStats(id, rectCount, performance.now() - paintStart)
}

/** 上报上屏吞吐（每 5 秒一条） */
function reportPaintStats(id: string, rects: number, ms: number) {
  const now = performance.now()
  let s = paintStats.get(id)
  if (!s) {
    s = { frames: 0, rects: 0, ms: 0, at: now }
    paintStats.set(id, s)
  }
  s.frames += 1
  s.rects += rects
  s.ms += ms
  const elapsed = now - s.at
  if (elapsed < 5000) return
  const secs = elapsed / 1000
  report('info', 'web.desktop.paint', '桌面画面上屏吞吐', {
    fps: Math.round((s.frames / secs) * 10) / 10,
    avgMs: Math.round((s.ms / s.frames) * 100) / 100,
    avgRects: Math.round((s.rects / s.frames) * 10) / 10,
  })
  paintStats.set(id, { frames: 0, rects: 0, ms: 0, at: now })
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
  const map = viewMaps.get(id) ?? updateViewMap(id)
  if (!map || map.scale <= 0) return { x: 0, y: 0 }
  const size = remoteSize(id)
  const cx = ev.clientX - map.rect.left
  const cy = ev.clientY - map.rect.top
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

/** 全屏时工具条是否浮出（鼠标移到画面顶部时出现，移开即收） */
const chromeVisible = ref(false)

/**
 * 全屏时把鼠标移到画面顶部 → 浮出工具条（用来退出全屏/断开）
 *
 * Esc 不占用（那是远端最常用的键），所以全屏的退路就靠这里 + F11。
 */
function onWrapMouseMove(ev: MouseEvent) {
  if (!desktopFullscreen.value) {
    chromeVisible.value = false
    return
  }
  const stage = wrapEl.value?.querySelector('.dt-stage')
  if (!stage) return
  const top = stage.getBoundingClientRect().top
  chromeVisible.value = ev.clientY - top < 90
}

function onWindowKeyDown(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (!paneVisible()) return
  // F11 退出系统全屏；Esc 不拦——它是远端最常用的键（关对话框、退出程序），
  // 远端收不到 Esc 比看不见退路更麻烦，退出系统全屏用 F11 或鼠标移到画面顶部唤出工具条
  if (ev.key === 'F11' && (desktopWindowFullscreen.value || desktopFullscreen.value)) {
    ev.preventDefault()
    if (desktopWindowFullscreen.value) void setDesktopWindowFullscreen(false)
    else setDesktopFullscreen(false)
    return
  }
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
  layoutCanvas(id)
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

/**
 * 铺满窗口：隐藏应用外壳（页签、侧栏、状态栏、底部文件面板），画面填满窗口。
 *
 * 标题栏**保留**（用户要求留出窗口标题栏）。
 * 注意这不是系统全屏——窗口本身不动，用户随时能还原，也不会「进得去出不来」。
 */
function toggleFullscreen() {
  setDesktopFullscreen(!desktopFullscreen.value)
}

/**
 * 系统全屏：切到原生窗口全屏（接管整块屏幕）。
 *
 * 只有用户显式点击才切；F11 可以退出。退出系统全屏后仍保持「铺满窗口」，
 * 画面不会突然掉回小窗口。
 */
async function toggleWindowFullscreen() {
  await setDesktopWindowFullscreen(!desktopWindowFullscreen.value)
  if (desktopWindowFullscreen.value) {
    // 全屏铺多屏：把本机显示器布局发给远端（服务端按 RDPEDISP 铺开）
    // 只在用户显式进系统全屏时才做——改远端显示器会让远端整屏重刷
    await spreadToAllDisplays()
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

/**
 * 挂上或更新原生渲染视图
 *
 * Windows 上**不挂**：WebView2（DirectComposition）的合成层永远盖在同级的
 * GDI 子窗口之上，原生子视图建好了也看不见——画面会变成一块黑（前端在原生
 * 模式下不再画布兜底）。实测：原生视图上屏日志正常，屏幕仍是黑的。
 * 因此 Windows 统一走画布渲染（脏矩形上屏 + 浏览器合成器缩放）。
 */
async function syncNativeView(id: string) {
  if (nativeFailed.has(id)) return
  if (detectPlatform() === 'windows') return
  const rect = canvasRect(id)
  if (!rect || rect.width <= 0 || rect.height <= 0) {
    // 画布还没布局好（尺寸为 0）：不算失败，等下一次布局事件再试
    report('info', 'web.desktop.native_attach_skip', '原生视图挂载跳过：画布尺寸为 0', {
      session: id,
      rect: rect ? `${rect.width}x${rect.height}` : 'null',
    })
    return
  }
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
  const result = await attachNativeView(id, rect, dpr, mode)
  report('info', 'web.desktop.native_attach_result', '原生视图挂载结果', {
    session: id,
    result,
    rect: `${rect.width.toFixed(0)}x${rect.height.toFixed(0)}`,
    dpr,
    mode,
  })
  if (result !== 'ok') {
    // 只有「真的挂不上」才永久回退画布；后端会话还没就绪时稍后重试
    if (result === 'fail') nativeFailed.add(id)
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
      layoutCanvas(s.id)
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
    layoutCanvas(id)
    const s = surfaces.get(id)
    if (s) paint(id, s)
    canvasEls.get(id)?.focus()
    void syncNativeView(id)
    requestFollowSize()
  })
})

// 远端分辨率变了：画布尺寸与原生视图位置都要跟着更新
watch(
  () => {
    const id = activeId.value
    if (!id) return ''
    const s = remoteSize(id)
    return `${s.width}x${s.height}`
  },
  () => {
    const id = activeId.value
    if (!id) return
    layoutCanvas(id)
    void syncNativeView(id)
  },
)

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
  <div
    ref="wrapEl"
    class="desktop-wrap"
    :class="{ 'has-sessions': desktopSessions.length > 0 }"
    @mousemove="onWrapMouseMove"
  >
    <!-- 工具条：独立一行，不压画面（原生渲染视图盖在画面上，会挡住浮在画面上的控件）
         全屏时整行收起：用户要的是「连上边的标题栏都没有」，画面直接占满整窗；
         鼠标移到画面顶部时工具条浮出（可点全屏按钮退出全屏），Esc 留给远端。 -->
    <div
      v-if="activeId"
      class="dt-tools"
      :class="{ 'dt-tools-float': desktopFullscreen, 'dt-tools-show': chromeVisible }"
      @mouseenter="chromeVisible = true"
      @mouseleave="chromeVisible = false"
    >
      <span class="dt-proto">{{ activeInfo?.protocol ?? '桌面' }}</span>
      <span class="dt-size">{{ activeSize.width }}×{{ activeSize.height }}</span>
      <span v-if="rttText" class="dt-rtt" title="服务端自报的网络往返延迟">{{ rttText }}</span>
      <span v-if="activeInfo && !activeInfo.encrypted" class="dt-warn" title="该连接未加密，建议改用 SSH 隧道">
        未加密
      </span>
      <button :title="desktopScaleMode === 'fit' ? '切换为 1:1' : '切换为适应窗口'" @click="toggleScale">
        {{ desktopScaleMode === 'fit' ? '适应' : '1:1' }}
      </button>
      <button :title="desktopFullscreen ? '还原窗口布局' : '铺满窗口（隐藏页签与文件面板，保留标题栏）'" @click="toggleFullscreen">
        {{ desktopFullscreen ? '还原' : '铺满' }}
      </button>
      <button :title="desktopWindowFullscreen ? '退出系统全屏（F11）' : '系统全屏'" @click="toggleWindowFullscreen">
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

/* 全屏时工具条浮在画面顶部：默认透明，鼠标移上去才显形
   （全屏要的是「一点界面都没有」，但必须留一条退路） */
.dt-tools-float {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  z-index: 20;
  border-bottom: none;
  border-radius: 0 0 8px 8px;
  opacity: 0;
  pointer-events: none;
  transition: opacity 0.15s ease;
}
.dt-tools-float.dt-tools-show {
  opacity: 1;
  pointer-events: auto;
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
  /* 尺寸与位置由 JS 按「适应窗口」的映射算好后内联设置：
     画布后备存储固定为远端原生分辨率，缩放交给浏览器合成器 */
  left: 0;
  top: 0;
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
