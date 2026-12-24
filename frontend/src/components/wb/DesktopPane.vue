<script setup lang="ts">
/**
 * 远程桌面面板：每个桌面会话一个画布。
 *
 * 数据流：后端帧（0x0B 脏矩形）→ stores/desktop.ts 解码进 ImageData
 *         → 本面板按缩放模式贴到画布
 * 输入流：画布上的键鼠事件 → stores/desktop.ts → 后端 → 远端
 */
import { invoke } from '@tauri-apps/api/core'
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import {
  alignMacroblock, attachDesktop, attachNativeView, backendIds, connectTraces, desktopFps,
  desktopFpsBadge, desktopPointers, desktopRtt, desktopScaleMode, desktopStagePixels,
  desktopToolbarPinned, desktopTraffic,
  detachNativeView, infos, isNativeSuspended, nativeViews, refreshDesktopFps,
  remoteClipboards, remoteClipFiles, sendDesktopInput, setDesktopFpsBadge, setDesktopToolbarPinned,
  setRemoteClipboard, surfaces, unattachDesktop, updateNativeView,
  type ConnectTrace, type ConnectTraceStage, type DesktopSurface,
} from '../../stores/desktop'
import {
  activeSession, activeSessionId, appView, attachDesktopSession, closeSession,
  desktopWindowFullscreen, reconnectBackend, rehostSession, sessions, setDesktopWindowFullscreen,
} from '../../stores/session'
import { toast } from '../../composables/useToast'
import { report } from '../../stores/applog'
import { updateHost } from '../../stores/hosts'
import DesktopTabStrip from './DesktopTabStrip.vue'
import type { Host } from '../../types'

/** 会话 id → 画布元素 */
const canvasEls = new Map<string, HTMLCanvasElement>()
/** 会话 id → 画面映射（CSS 像素：scale = 一个远端像素占多少 CSS 像素，
 *  dx/dy = 画面在容器里的居中偏移，rect = 容器在视口里的位置，
 *  exact = 直贴（1:1，尺寸与位置都不取整）） */
const viewMaps = new Map<string, { scale: number; dx: number; dy: number; exact: boolean; rect: { left: number; top: number } }>()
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
/** 画面区（.dt-stage）：尺寸变化才是原生视图要跟着动的信号 */
const stageEl = ref<HTMLElement | null>(null)
let resizeObs: ResizeObserver | null = null

/* ---- 悬浮工具条（HUD）---- */

/** HUD 元素：量它的高度就知道画面要让出多少 */
const hudEl = ref<HTMLElement | null>(null)
/** HUD 实测高度（px）：画面顶部要让出这一条 */
const hudH = ref(0)
/** 指针是否在工具条上 */
const hudHover = ref(false)
/** 指针靠近顶部唤出的状态（钉住 / 面板展开时不靠它） */
const hudByPointer = ref(false)
/** HUD 高度观察器：工具条内容变了要重新量 */
let hudObs: ResizeObserver | null = null
/** 收起前的停留时间（ms）：指针离开后还留一会儿，别一碰就走 */
const HUD_LINGER_MS = 2500
/** 自动收起的计时器 */
let hudTimer: number | null = null
/** 帧率统计轮询定时器 */
let fpsTimer: number | null = null

/** 桌面会话（connType 为 vnc/rdp） */
const desktopSessions = computed(() => sessions.value.filter(s => s.host.connType === 'vnc' || s.host.connType === 'rdp'))
const activeId = computed(() => {
  const id = activeSessionId.value
  return id && desktopSessions.value.some(s => s.id === id) ? id : null
})

/** 当前会话的信息与画面尺寸 */
const activeInfo = computed(() => (activeId.value ? infos.get(activeId.value) ?? null : null))
const activeSize = computed(() => (activeId.value ? remoteSize(activeId.value) : { width: 0, height: 0 }))

/**
 * 远端分辨率
 *
 * 画布路径：取 surfaces（画面缓冲的实际尺寸），它是实时的——远端换了分辨率
 * 它立刻跟着变。infos 只是**连接时**的快照，拿它当准会让画布按旧尺寸布局。
 *
 * 原生路径：帧不再进前端，surfaces 不会更新（会冻结在旧尺寸），
 * 这时以 infos 为准——后端在原生路径下仍会回 FRAME_DESKTOP_INFO 更新它。
 */
function remoteSize(id: string): { width: number; height: number } {
  const native = isNative(id)
  const info = infos.get(id)
  if (native) {
    if (info && info.width > 0) return { width: info.width, height: info.height }
    const s = surfaces.get(id)
    return { width: s?.width ?? 0, height: s?.height ?? 0 }
  }
  const s = surfaces.get(id)
  if (s && s.width > 0) return { width: s.width, height: s.height }
  if (info && info.width > 0) return { width: info.width, height: info.height }
  return { width: 0, height: 0 }
}

/** 该会话是否走原生渲染（画面直接画进平台原生子视图） */
function isNative(id: string | null): boolean {
  if (!id) return false
  return nativeViews.get(id)?.native === true
}

/** 远端剪贴板文本 */
const remoteClip = computed(() => (activeId.value ? remoteClipboards.get(activeId.value) ?? '' : ''))
/** 剪贴板文件批次（远端复制来的 / 本机拖进画面的） */
const remoteFiles = computed(() => {
  const id = activeId.value
  return id ? remoteClipFiles.get(id) ?? null : null
})
/** 已经提示过的文件批次（会话 id → seq）：换标签页时不重复提示旧批次 */
const fileNoticeSeq = new Map<string, number>()
/** 新一批剪贴板文件 → 提示 */
watch(() => remoteFiles.value?.seq, seq => {
  const id = activeId.value
  const files = remoteFiles.value
  if (!id || seq == null || !files?.names.length) return
  if ((fileNoticeSeq.get(id) ?? -1) >= seq) return
  fileNoticeSeq.set(id, seq)
  const names = files.names
  if (files.direction === 'local') {
    // 本机拖进画面的文件：已放进本机剪贴板，远端按 Ctrl+V 即可取到
    toast(
      `已把 ${names.length} 个文件放进剪贴板：${names.join('、')}（在远端按 Ctrl+V 即可粘贴）`,
      'ok',
      4500,
    )
    return
  }
  toast(
    `远端复制了 ${names.length} 个文件到本机剪贴板：${names.join('、')}（在访达中按 ⌘V 即可保存）`,
    'ok',
    4500,
  )
})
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

/* ============================================================
 *  连接过程卡片
 *
 *  对标 motty 的连接卡片（`internal/workbench/connect_page.go`）：
 *  阶段轨道 + 每段耗时 + 失败面板 + 总耗时。
 *
 *  数据来自后端推来的连接轨迹快照（`stores/desktop.ts` 的 connectTraces）：
 *  后端每结束一段握手就推一次全量快照，前端只管画。
 * ============================================================ */

/** 当前会话的连接轨迹 */
const activeTrace = computed<ConnectTrace | null>(() =>
  activeId.value ? connectTraces.get(activeId.value) ?? null : null,
)

/**
 * 连接卡片是否该出现
 *
 * 只在「正在连」与「连失败」时出现：连上了卡片就没意义（画面已经在那儿），
 * 连过之后又断开的会话走原来的「会话已断开」浮层。
 *
 * 会话已经 online 时一律不显示：万一远端一直没送首帧（轨迹停在「首帧画面」），
 * 卡片也不能一直盖着画面。
 */
const traceCard = computed<ConnectTrace | null>(() => {
  const t = activeTrace.value
  if (!t) return null
  if (activeSession.value?.state === 'online') return null
  return t.state === 'running' || t.state === 'failed' ? t : null
})

/** 卡片上的本机时钟（毫秒）：让「进行中」那一段与总耗时走成活的 */
const traceNow = ref(performance.now())
let traceTimer: number | null = null
watch(
  traceCard,
  card => {
    if (card && traceTimer === null) {
      traceTimer = window.setInterval(() => {
        traceNow.value = performance.now()
      }, 200)
    } else if (!card && traceTimer !== null) {
      window.clearInterval(traceTimer)
      traceTimer = null
    }
  },
  { immediate: true },
)
onUnmounted(() => {
  if (traceTimer !== null) window.clearInterval(traceTimer)
})

/** 总耗时（毫秒）：快照里的数值 + 快照到达之后本机又走过的时间 */
const traceTotalMs = computed(() => {
  const t = traceCard.value
  if (!t) return 0
  return t.totalMs + Math.max(0, traceNow.value - t.receivedAt)
})

/** 某个阶段的耗时（毫秒）；还没轮到的阶段为 null */
function stageMs(stage: ConnectTraceStage, t: ConnectTrace): number | null {
  if (stage.state === 'done' || stage.state === 'failed') return stage.ms ?? 0
  if (stage.state !== 'active') return null
  const started = stage.startedAtMs ?? 0
  return Math.max(0, t.totalMs - started) + Math.max(0, traceNow.value - t.receivedAt)
}

/** 毫秒 → 人类可读：不到 1 秒给毫秒，超过给秒 */
function fmtMs(ms: number | null): string {
  if (ms == null) return ''
  if (ms < 1000) return `${Math.round(ms)} ms`
  return `${(ms / 1000).toFixed(ms < 10000 ? 2 : 1)} s`
}

/** 总耗时 → m:ss（对标 motty 的「已用时 m:ss」） */
function fmtElapsed(ms: number): string {
  const total = Math.floor(ms / 1000)
  const m = Math.floor(total / 60)
  const s = total % 60
  return `${m}:${String(s).padStart(2, '0')}`
}

/** 失败发生在哪一段（阶段标题） */
const failedStageTitle = computed(() => {
  const t = traceCard.value
  if (!t?.failedStage) return ''
  return t.stages.find(s => s.key === t.failedStage)?.title ?? ''
})

/** 卡片底部的一句话：说清楚现在是在检测、还是已经断了 */
const traceFootText = computed(() => {
  const t = traceCard.value
  if (!t) return ''
  if (t.state === 'failed') return t.attempt > 1 ? `第 ${t.attempt} 次尝试仍失败` : '连接失败'
  return t.attempt > 1 ? `第 ${t.attempt} 次尝试` : '正在检测连接过程'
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
 * 画面的「每 CSS 像素对应多少设备像素」
 *
 * 就是 devicePixelRatio：WebView2 的 CSS 视口按 dpr 缩放（实测 dpr=1.5 时
 * CSS 视口 1707×1019、物理像素 2560×1528），后端按「上报矩形 × dpr =
 * 设备像素」换算，两边必须用同一个 dpr。
 */
function viewDpr(): number {
  return window.devicePixelRatio || 1
}

/**
 * HUD 带高度兜底（CSS 像素）
 *
 * HUD 元素是悬浮工具条（`height: 30px`，含 1px 下边框——全局是
 * `box-sizing: border-box`，所以实测 offsetHeight 就是 30）。元素还没挂上
 * 时量不到，先按这个常量扣掉，免得把画面区高度算大（远端比画面区高 →
 * 只能缩着显示 → 发虚）。
 */
const HUD_BAND_FALLBACK = 30

/**
 * 画面区的物理像素尺寸（宽 × 高）
 *
 * 远端分辨率按它请求：远端 == 画面区物理像素 → 客户端 1:1 直贴。
 * 高度要扣掉顶部让给悬浮工具条的那一条（HUD 带）——画面从这条带下方开始，
 * 跟 `computeViewMap` 用的是同一把尺，两边才对得上。
 *
 * 工具条面板不参与这个算式：面板落在 HUD 带里（`position: absolute`），
 * 开合它改的是「工具条那一行里放了什么」，画面区尺寸一点不变，所以
 * 跟随目标也不变——开合面板不会改远端分辨率，更不会触发重连。
 */
function stagePixels(): { width: number; height: number } | null {
  const stage = stageEl.value
  if (!stage) return null
  const r = stage.getBoundingClientRect()
  // 画面区还没布局出来（面板隐藏着、尺寸为 0）：当作没有画面区
  if (r.width <= 0 || r.height <= 0) return null
  const dpr = viewDpr()
  const band = hudH.value > 0 ? hudH.value : HUD_BAND_FALLBACK
  return {
    width: Math.round(r.width * dpr),
    height: Math.round(Math.max(1, r.height - band) * dpr),
  }
}

/**
 * 把画面区尺寸发布到 store：连接时按它请求远端分辨率。
 *
 * 没有画面区（面板还没挂载/隐藏着）就置空，连接退回按窗口尺寸请求。
 */
function publishStagePixels() {
  const px = stagePixels()
  const cur = desktopStagePixels.value
  if (!px) {
    if (cur) desktopStagePixels.value = null
    return
  }
  if (cur && cur.width === px.width && cur.height === px.height) return
  desktopStagePixels.value = px
}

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
  const dpr = viewDpr()
  // 顶部让出 HUD 带（悬浮工具条 + 帧率角标）：
  // 只有画面矩形之外的网页元素才看得见、点得到（原生视图盖在 webview 之上）
  //
  // 量不到时按兜底常量扣，与 `stagePixels` 用同一把尺：HUD 是 v-if 挂上去的，
  // 第一帧到达时可能还没量到（hudH=0）。那时按「整块画面区」排版，画布就比
  // 真实画面高 30px，等 HUD 量到再缩回去——画面当着用户的面跳一下。
  const band = hudH.value > 0 ? hudH.value : HUD_BAND_FALLBACK
  const availH = Math.max(1, rect.height - band)
  const oneToOne = desktopScaleMode.value !== 'fit'
  // 适应窗口的缩放比：一个远端像素占多少 CSS 像素
  const fitScale = Math.min(rect.width / size.width, availH / size.height, MAX_SCALE)
  // 1:1 的缩放比：一个远端像素占 1/dpr 个 CSS 像素（正好一个物理像素）
  const exactScale = 1 / dpr
  // scale：一个远端像素占多少 CSS 像素
  let scale = oneToOne ? exactScale : fitScale
  // 直贴 = 一个远端像素正好占一个物理像素（不缩放）
  let exact = oneToOne
  // 1:1 的画面比画面区大时（远端分辨率高于窗口）退回适应窗口。
  //
  // 画面一旦超出画面区，原生视图（webview 之上的兄弟视图）就会盖住工具条与
  // 工具条面板，前端画布也会溢出画面区——两层都会糊到面板上。后端原生视图按
  // 前端上报的矩形摆放，两边必须用同一条缩放规则，否则画面与鼠标坐标会错开。
  if (oneToOne && (size.width * scale > rect.width + 0.5 || size.height * scale > availH + 0.5)) {
    scale = fitScale
    exact = false
  }
  // 适应窗口算出来的缩放比**正好**是 1/dpr 时，直接按 1:1 贴（不缩放）。
  //
  // 远端分辨率就是按画面区物理像素请求的（§13.4），宏块对齐后只差半个像素；
  // 这点差值交给浏览器重采样反而把文字弄虚。差得多（远端比画面区小很多或
  // 大很多）时仍然按适应窗口铺满。
  if (!oneToOne && fitScale >= exactScale && fitScale <= exactScale * 1.02) {
    scale = exactScale
    exact = true
  }
  let dx = (rect.width - size.width * scale) / 2
  // 画面在舞台里的原点：HUD 带下方居中（带的高度算进偏移，鼠标换算才对得上）
  let dy = band + (availH - size.height * scale) / 2
  if (exact && dpr > 0) {
    // 直贴时把原点对齐到设备像素网格（motty place() 的 snap）：
    // 起点落在整数物理像素上，画布的每个远端像素才正好对应一个物理像素
    dx = Math.round(dx * dpr) / dpr
    dy = Math.round(dy * dpr) / dpr
  }
  return {
    scale,
    dx,
    dy,
    /** 直贴（1:1，不缩放）：尺寸与位置都不能取整，否则浏览器会重采样 */
    exact,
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
  // 直贴时**不能取整**：远端 3344 像素、dpr=1.5 → CSS 宽 2229.33，
  // 取整成 2229 就变成 3333.5 个物理像素，浏览器只好重采样（文字发虚）。
  const dw = Math.max(1, map.exact ? size.width * map.scale : Math.round(size.width * map.scale))
  const dh = Math.max(1, map.exact ? size.height * map.scale : Math.round(size.height * map.scale))
  canvas.style.width = `${dw}px`
  canvas.style.height = `${dh}px`
  // 位置同理：直贴时原点已对齐到设备像素网格，取整会把它拽偏半像素
  canvas.style.left = `${map.exact ? map.dx : Math.round(map.dx)}px`
  canvas.style.top = `${map.exact ? map.dy : Math.round(map.dy)}px`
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
  // 原生渲染时画面由平台子视图负责，这里不再画；
  // 让位中（浮层压着画面）除外——原生视图退场了，画面要靠画布上那张静止帧撑着
  if (isNative(id) && !isNativeSuspended(id)) return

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

/** 修饰键（Ctrl/Alt/Shift/Meta）本身是不是一个键 */
function isModCode(code: string) {
  return /^(Control|Alt|Shift|Meta)(Left|Right)$/.test(code)
}

/** 已经按下、且已通知远端的修饰键 */
const heldMods = new Set<string>()

/** 当前按住的修饰键：`(code, key, 是否按住)` */
function modStates(ev: KeyboardEvent) {
  return [
    ['ControlLeft', 'Control', ev.ctrlKey] as const,
    ['AltLeft', 'Alt', ev.altKey] as const,
    ['ShiftLeft', 'Shift', ev.shiftKey] as const,
    ['MetaLeft', 'Meta', ev.metaKey] as const,
  ]
}

/**
 * 组合键：先把修饰键本身按下去
 *
 * 远端的 Ctrl+C / Ctrl+V 靠的是「Ctrl 按住 + C」的按键序列。只发 C 的话，
 * 远端收到的是光秃秃的字母 c，组合键全部失效——共享剪贴板（远端复制 →
 * 本机粘贴）与拖放上传（远端 Ctrl+V 取文件）都卡在这一步。
 */
function pressMods(id: string, ev: KeyboardEvent) {
  for (const [code, key, active] of modStates(ev)) {
    if (!active || heldMods.has(code)) continue
    heldMods.add(code)
    void sendDesktopInput(id, { type: 'key', code, key, down: true })
  }
}

/** 组合键松开时抬掉修饰键 */
function releaseMods(id: string, ev: KeyboardEvent) {
  for (const [code, key, active] of modStates(ev)) {
    if (active || !heldMods.has(code)) continue
    heldMods.delete(code)
    void sendDesktopInput(id, { type: 'key', code, key, down: false })
  }
}

function onKeyDown(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (inputReleased.value) return
  if (!paneVisible()) return
  // 输入法组合中：不拦默认行为，也不重发按键——字符由 compositionend 统一发。
  //
  // 必须先判断再 preventDefault：Windows 中文输入法下按键的 key 是 'Process'
  // （isComposing / keyCode 229），拦掉默认行为会直接吞掉 IME 的输入，既不会
  // 产生组合提交、也不会走普通按键，远端一个字都收不到。
  if (composing || ev.isComposing || ev.key === 'Process') return
  // 浏览器默认行为会吃掉这些键（Tab 切焦点、F5 刷新、⌘R 刷新等）
  ev.preventDefault()
  pressMods(id, ev)
  heldKeys.set(ev.code, ev.key)
  if (isModCode(ev.code)) heldMods.add(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: true })
}

function onKeyUp(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (inputReleased.value) return
  if (!paneVisible()) return
  if (composing || ev.isComposing || ev.key === 'Process') return
  ev.preventDefault()
  heldKeys.delete(ev.code)
  if (isModCode(ev.code)) heldMods.delete(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: false })
  releaseMods(id, ev)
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
  if (inputReleased.value) return
  if (!paneVisible()) return
  // F11 退出系统全屏；Esc 不拦——它是远端最常用的键（关对话框、退出程序），
  // 远端收不到 Esc 比看不见退路更麻烦，退出系统全屏用 F11 或鼠标移到画面顶部唤出工具条
  if (ev.key === 'F11' && desktopWindowFullscreen.value) {
    ev.preventDefault()
    void setDesktopWindowFullscreen(false)
    return
  }
  if (ev.target === imeEl.value) return // IME 框自己有处理，避免重复发
  if (isUserTyping(ev.target)) return // 用户在别的输入框里打字
  if (composing || ev.isComposing || ev.key === 'Process') return
  // **带修饰键的组合键也要发给远端**。
  //
  // 以前这里是 `if (ev.metaKey || ev.ctrlKey || ev.altKey) return`——把组合键
  // 整个扔给「应用快捷键」，结果远端按 Ctrl+C / Ctrl+V 毫无反应。共享剪贴板
  // （远端复制→本机粘贴）与拖放上传（远端 Ctrl+V 取文件）都卡在这一步。
  //
  // 桌面会话里键鼠本来就是交给远端的，想用本机快捷键可以先点工具条的
  // 「释放键鼠」。
  if (ev.ctrlKey || ev.altKey || ev.metaKey) {
    // 拦下 webview 的默认行为：它会把选中的网页内容复制到本机剪贴板，
    // 顺手改写剪贴板、和远端抢。
    ev.preventDefault()
  }
  if (!isModCode(ev.code)) pressMods(id, ev)
  heldKeys.set(ev.code, ev.key)
  if (isModCode(ev.code)) heldMods.add(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: true })
}

function onWindowKeyUp(ev: KeyboardEvent) {
  const id = activeId.value
  if (!id) return
  if (inputReleased.value) return
  if (!paneVisible()) return
  if (ev.target === imeEl.value) return
  if (isUserTyping(ev.target)) return
  if (composing || ev.isComposing || ev.key === 'Process') return
  heldKeys.delete(ev.code)
  if (isModCode(ev.code)) heldMods.delete(ev.code)
  void sendDesktopInput(id, { type: 'key', code: ev.code, key: ev.key, down: false })
  releaseMods(id, ev)
}

function onMouseMove(ev: MouseEvent) {
  const id = activeId.value
  if (!id) return
  if (inputReleased.value) return
  const { x, y } = toRemote(id, ev)
  const buttons = buttonMasks.get(id) ?? 0
  void sendDesktopInput(id, { type: 'pointer', x, y, buttons })
}

function onMouseDown(ev: MouseEvent) {
  const id = activeId.value
  if (!id) return
  if (inputReleased.value) return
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
  if (inputReleased.value) return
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
  if (inputReleased.value) return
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

/* ============================================================
 *  工具条菜单（对标 motty 的桌面工具条）
 * ============================================================ */
/** 远端 DPI 缩放档位：对标 motty 的 scaleLevels */
const SCALE_LEVELS = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500]

/**
 * 常用远端分辨率（display control 通道即时切换）
 *
 * 这里写的是**名义**分辨率；实际下发给远端时会按 H.264 宏块（16×16）对齐
 * （1440×900 → 1440×896、1920×1080 → 1920×1072），所以按钮的选中态要拿
 * 对齐后的值比对，否则选了之后按钮不会亮。
 */
const RESOLUTIONS: [number, number][] = [
  [1024, 768], [1280, 720], [1280, 800], [1440, 900],
  [1600, 900], [1920, 1080], [2560, 1440],
]

/** 名义分辨率 → 实际下发给远端的尺寸（按宏块对齐，与后端同一口径） */
function alignedResolution(w: number, h: number): [number, number] {
  return [alignMacroblock(w, 640, 7680), alignMacroblock(h, 480, 4320)]
}

/** 当前会话是不是 RDP（VNC 没有 Ctrl+Alt+Del，也没有分辨率通道） */
const isRdp = computed(() => activeSession.value?.host.connType === 'rdp')

/**
 * 主机是否开启了 RDP 共享剪贴板
 *
 * 这是握手参数（建连时决定要不要开 CLIPRDR 通道），改后要重连才生效。
 */
const rdpClipShared = computed(() => !!activeSession.value?.host.rdpClipboard)

/** 说明 RDP 共享剪贴板的行为（点一下说明，比两个一次性按钮更有用） */
function explainRdpClipboard() {
  if (!rdpClipShared.value) {
    toast('本主机未开启「共享剪贴板」：在主机设置 →「剪贴板与联动」里打开后重连，才能与远端互传文本与文件', 'warn', 3600)
    return
  }
  toast('共享剪贴板已开启：远端复制的文本/文件直接落在本机剪贴板；本机复制的文件可在远端粘贴；把文件拖进画面也会进剪贴板', 'ok', 3600)
}

/**
 * 1:1 的画面比画面区大时（远端分辨率高于窗口）已退回适应窗口
 *
 * 画面一旦超出画面区，原生视图（webview 之上的兄弟视图）就会盖住工具条与
 * 工具条面板，工具条上的提示要写清楚，别让人以为还是 1:1。
 */
const oneToOneDegraded = computed(() => {
  const id = activeId.value
  if (!id || desktopScaleMode.value === 'fit') return false
  const stage = stageEl.value
  const size = remoteSize(id)
  if (!stage || !size.width || !size.height) return false
  const r = stage.getBoundingClientRect()
  if (r.width <= 0 || r.height <= 0) return false
  const dpr = viewDpr()
  // 与 computeViewMap 同一把尺：顶部还要让出 HUD 带
  const availH = Math.max(1, r.height - hudH.value)
  return size.width / dpr > r.width + 0.5 || size.height / dpr > availH + 0.5
})

/**
 * 工具条面板：展开在工具条与画面之间的一行。
 *
 * 为什么不用浮层下拉菜单（原来的 ContextMenu）：原生渲染视图是 webview 的
 * 兄弟视图、盖在 webview 之上，浮在画面矩形上的浮层会被画面盖住、点不到
 * （原生层还会在画面矩形内吞掉鼠标事件，浮层在画面上时根本收不到点击）。
 * 面板落在画面矩形之外，永远可见可点；代价是画面区让出这一行的高度
 * （画面区尺寸变了，原生视图几何会跟着更新）。
 */
type PanelKind = 'tabs' | 'quality' | 'resolution' | null
const panelKind = ref<PanelKind>(null)

/** 点同一个按钮收起，点另一个按钮换面板 */
function togglePanel(kind: Exclude<PanelKind, null>) {
  panelKind.value = panelKind.value === kind ? null : kind
}

/**
 * 面板内容实际按哪个档位渲染（比 `panelKind` 晚一点松开）
 *
 * 收起时不能立刻把内容 v-if 掉：`.dt-panel-host` 收的是 `max-height`
 * （0.22s 过渡），里面空了以后实际高度就是 0，过渡没东西可缩，一行会在
 * 一帧之内塌掉——画面区跟着瞬间长回去，画面「啪」地弹大 4%（实测
 * 0.9617 → 1.0 只隔了一帧）。多留一段时间让收起动画有内容可缩，
 * 开与合才是同一条曲线。
 */
const panelRender = ref<PanelKind>(null)
let panelRenderTimer: number | null = null
watch(panelKind, kind => {
  if (panelRenderTimer != null) {
    window.clearTimeout(panelRenderTimer)
    panelRenderTimer = null
  }
  if (kind) {
    panelRender.value = kind
    return
  }
  panelRenderTimer = window.setTimeout(() => {
    panelRenderTimer = null
    panelRender.value = null
  }, 260)
})

/** 当前画质档位（面板上标出当前选中项） */
const qualityState = computed(() => {
  const host = activeSession.value?.host
  return {
    depth: host?.rdpColorDepth ?? 32,
    lossy: !!host?.rdpLossy,
    scale: host?.rdpScale ?? '100',
  }
})

/** 当前远端分辨率档位 */
const resolutionState = computed(() => {
  const host = activeSession.value?.host
  return {
    // 没定固定分辨率就算「跟随画面区」（默认档位）
    follow: !(host?.rdpWidth && host?.rdpHeight),
    width: host?.rdpWidth,
    height: host?.rdpHeight,
  }
})

// 切到非桌面会话时整个面板被隐藏：回来时别留着一行空的
watch(activeId, id => { if (!id) panelKind.value = null })

/** 改连接级画质：写回主机配置并重连（色深/压缩/DPI 都是握手参数） */
async function applyQuality(patch: Partial<Host>) {
  const s = activeSession.value
  const host = s?.host
  if (!s || !host) return
  panelKind.value = null
  const updated = await updateHost(host.id, patch, host.connType)
  // updateHost 会**换掉** hosts 里的主机对象，会话还指着旧对象：
  // 不把会话指回来，重连时用的就是旧参数（画质改了不生效），
  // 工具条上的档位也不会跟着亮。
  if (updated) rehostSession(host.id, updated)
  await reconnectBackend(s.id)
  toast('画质已更新，正在重连', 'ok', 1500)
}

/** 改远端分辨率：display control 通道即时生效，同时写回主机配置 */
async function applyResolution(w?: number, h?: number) {
  const s = activeSession.value
  const host = s?.host
  const backendId = s ? backendIds.get(s.id) : undefined
  panelKind.value = null
  if (!host) return
  // 固定尺寸与「跟随画面区」互斥：选固定尺寸就写死尺寸，跟随就清掉固定尺寸
  // （判定只看有没有尺寸：都填 = 固定，都没填 = 跟随）
  const follow = w === undefined && h === undefined
  // 固定尺寸也按宏块对齐（后端连接时是同一口径）：不提前对齐的话，
  // 连接后远端是 1440×896、这里显示的却是 1440×900，对不上。
  const aw = follow || !w ? undefined : alignMacroblock(w, 640, 7680)
  const ah = follow || !h ? undefined : alignMacroblock(h, 480, 4320)
  const updated = await updateHost(
    host.id,
    { rdpWidth: aw, rdpHeight: ah },
    host.connType,
  )
  // 会话还指着旧的主机对象，不换回来工具条上的档位不会亮、重连也会用旧尺寸
  if (updated) rehostSession(host.id, updated)
  if (follow) {
    // 切到「跟随画面区」：立刻让远端改成当前画面区的大小（display control 即时生效）
    requestFollowSize()
    toast('远端分辨率改为跟随画面区', 'ok', 1800)
    return
  }
  if (!backendId || !aw || !ah) return
  try {
    await invoke('desktop_resize', { backendId, width: aw, height: ah, scaleFactor: 100 })
    // 对齐过的尺寸与按钮上的名义尺寸可能不同（如 1920×1080 → 1920×1072），
    // 说清楚，免得看着像按钮没生效
    const same = aw === w && ah === h
    toast(
      same
        ? `远端分辨率已改为 ${aw}×${ah}`
        : `远端分辨率已改为 ${aw}×${ah}（按 16 像素对齐）`,
      'ok',
      1800,
    )
  } catch {
    toast('服务端不支持改分辨率', 'err', 2000)
  }
}

/** 向远端发 Ctrl+Alt+Del（安全序列） */
async function sendCtrlAltDel() {
  const id = activeId.value
  const backendId = id ? backendIds.get(id) : undefined
  if (!backendId) return
  try {
    await invoke('desktop_ctrl_alt_del', { backendId })
    toast('已向远端发送 Ctrl+Alt+Del', 'ok', 1500)
  } catch {
    toast('发送 Ctrl+Alt+Del 失败', 'err', 2000)
  }
}

/** 键鼠是否已释放给本机：释放后键鼠不再发给远端 */
const inputReleased = ref(false)

/** 释放 / 交还键鼠 */
function toggleInputRelease() {
  inputReleased.value = !inputReleased.value
  if (inputReleased.value) releaseHeldKeys()
  toast(inputReleased.value ? '键鼠已释放给本机' : '键鼠已交还远端', 'ok', 1500)
}

/**
 * 全屏：整个应用窗口全屏（原生窗口全屏，接管整块屏幕）。
 *
 * 只有用户显式点击才切；F11 可以退出。
 *
 * 之前还有一档「铺满」（窗口不动、但把页签/侧栏/状态栏都藏起来给画面腾地方）。
 * 它已经去掉：那一档会把标签栏一起藏掉，桌面会话就成了关不掉的死角。
 * 现在默认就是普通窗口布局，标签栏常驻，多标签随时切；要大画面就点全屏。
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
 *  悬浮工具条（HUD）
 *
 *  工具条不再单独占一行，而是浮在画面区顶部：默认藏着，鼠标靠近顶部唤出，
 *  也可以钉住常驻。
 *
 *  为什么浮层不能压在画面上：原生渲染视图是 webview 的兄弟视图、盖在其上，
 *  画面矩形里的网页元素既会被画面盖住、也收不到点击（原生层会吞掉画面
 *  矩形内的鼠标事件）。所以工具条整条都放在画面矩形之外——画面区顶部让出
 *  一条 HUD 带，工具条与帧率角标都住在这一条里。代价是顶部少 30px 画面，
 *  换来工具条永远可见可点，实时画面也不用为它让位冻结。
 * ============================================================ */

/** HUD 是否显示：钉住、面板展开、指针靠近顶部，三者之一即可 */
const hudVisible = computed(
  () => desktopToolbarPinned.value || panelKind.value !== null || hudByPointer.value,
)

/** 指针靠近画面顶部：唤出工具条；离开则收起 */
function onStageMouseMove(ev: MouseEvent) {
  const stage = stageEl.value
  if (!stage) return
  const r = stage.getBoundingClientRect()
  if (ev.clientY - r.top <= hudH.value + 8) {
    showHud()
    return
  }
  if (!hudHover.value && !desktopToolbarPinned.value && !panelKind.value) {
    hideHud()
  }
}

/** 指针整个离开画面区：收起 */
function onStageMouseLeave() {
  if (desktopToolbarPinned.value || panelKind.value) return
  hideHud()
}

/** 唤出工具条，并安排自动收起 */
function showHud() {
  hudByPointer.value = true
  scheduleHudHide()
}

/** 收起工具条 */
function hideHud() {
  hudByPointer.value = false
  if (hudTimer != null) {
    window.clearTimeout(hudTimer)
    hudTimer = null
  }
}

/**
 * 一段时间没有操作就收起工具条
 *
 * 原生渲染时鼠标在画面里，网页收不到 mousemove，「指针离开顶部」这件事
 * 根本不会通知前端——只能靠这个计时器兜底收起来。
 */
function scheduleHudHide() {
  if (hudTimer != null) window.clearTimeout(hudTimer)
  hudTimer = window.setTimeout(() => {
    hudTimer = null
    if (desktopToolbarPinned.value || panelKind.value) return
    if (hudHover.value) {
      scheduleHudHide() // 指针还在工具条上：再等一轮
      return
    }
    hudByPointer.value = false
  }, HUD_LINGER_MS)
}

/** 钉住 / 取消钉住工具条 */
function togglePin() {
  const on = !desktopToolbarPinned.value
  setDesktopToolbarPinned(on)
  if (on) {
    hudByPointer.value = false
    if (hudTimer != null) {
      window.clearTimeout(hudTimer)
      hudTimer = null
    }
  } else {
    scheduleHudHide()
  }
}

/** 帧率角标开关（默认打开） */
function toggleFpsBadge() {
  setDesktopFpsBadge(!desktopFpsBadge.value)
}

/** 字节/秒 → 可读文本（B/s、KB/s、MB/s） */
function fmtBps(bps: number): string {
  if (!Number.isFinite(bps) || bps < 1) return '0 B/s'
  if (bps < 1024) return `${Math.round(bps)} B/s`
  if (bps < 1024 * 1024) {
    const kb = bps / 1024
    return `${kb < 10 ? kb.toFixed(1) : Math.round(kb)} KB/s`
  }
  return `${(bps / (1024 * 1024)).toFixed(1)} MB/s`
}

/**
 * 画面角标文字（左上角）：帧率 + 链路带宽
 *
 * 帧率口径是「客户端每秒真正上屏多少帧」= 远端每秒重绘多少次：
 * 远端画面静止时没有新帧，数字就是 0——显示「静止」而不是 0 FPS，
 * 免得看着像客户端卡住了。30/60 出现在画面持续变化时（滚动、动画、视频）。
 *
 * 带宽口径是会话链路的真实字节流量（最近三秒平均）：↓ 下行（远端画面），
 * ↑ 上行（键鼠输入、刷新请求、剪贴板等）；RDP / VNC 同口径。
 */
const fpsText = computed(() => {
  const id = activeId.value
  if (!id) return ''
  const fps = desktopFps.get(id)
  if (fps == null) return ''
  // 后端给的是最近三秒的平均帧率：远端不再重绘时它会慢慢归零，
  // 归零后显示「静止」，免得被误读成渲染故障
  const head = fps >= 0.5 ? `${Math.round(fps)} FPS` : '静止'
  const t = desktopTraffic.get(id)
  if (!t) return head
  return `${head} · ↓ ${fmtBps(t.rxBps)} ↑ ${fmtBps(t.txBps)}`
})

/**
 * 量 HUD 高度
 *
 * 画面要让出这条带，量错了画面就会压到工具条上（原生视图直接盖住它）。
 */
function observeHud() {
  hudObs?.disconnect()
  hudObs = null
  const el = hudEl.value
  if (!el) {
    hudH.value = 0
    return
  }
  hudH.value = el.offsetHeight
  hudObs = new ResizeObserver(() => { hudH.value = el.offsetHeight })
  hudObs.observe(el)
}

// 桌面会话出现/切换时重新量 HUD（元素是 v-if 挂上去的）
watch(activeId, () => { void nextTick(observeHud) }, { immediate: true })

// HUD 高度变了：画面要让出的高度跟着变，重新摆画面与原生视图
watch(hudH, () => {
  const id = activeId.value
  // HUD 带变了 → 画面区可用高度变了 → 跟随目标也跟着变
  publishStagePixels()
  if (!id) return
  layoutCanvas(id)
  const surf = surfaces.get(id)
  if (surf) paint(id, surf)
  void syncNativeView(id)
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
  const el = e.target as HTMLInputElement | null
  if (el) el.value = ''
  const id = activeId.value
  const text = e.data ?? ''
  if (id && text) void sendDesktopInput(id, { type: 'text', text })
}

/**
 * IME 直接插入的文字（未走 composition 事件）兜底
 *
 * Windows 中文输入法在英文半角等模式下可能直接把字符塞进输入框：既没有
 * keydown 可转发的普通键（key 是 'Process'），也没有 compositionend。
 * 这里把输入框里新出现的文字按文本发走并清空；组合提交那一下输入框已在
 * compositionend 清空，不会重复发送。
 */
function onImeInput(ev: Event) {
  if (composing) return
  if (ev instanceof InputEvent && (ev.isComposing || /composition/i.test(ev.inputType))) return
  const el = ev.target as HTMLInputElement | null
  if (!el) return
  const text = el.value
  if (!text) return
  el.value = ''
  const id = activeId.value
  if (id) void sendDesktopInput(id, { type: 'text', text })
}

/* ============================================================
 *  远端分辨率跟随（display control，仅 RDP）
 * ============================================================ */
/**
 * 画面区尺寸稳定下来再发跟随请求的等待时间（ms）
 *
 * 拖动窗口时画面区尺寸是**逐帧**变的，逐帧请求 = 逐帧改远端分辨率。
 * 服务端不支持显示控制通道时每次改分辨率都要重连，画面就一闪一闪的
 * （实测连续 9 步缩放重连了 2 次，拖动窗口时每隔一两秒闪一下）。
 * 等尺寸稳住再发一次，拖动过程一个请求都不发。
 */
const FOLLOW_SETTLE_MS = 250
/** 待发的跟随请求计时器 */
let followTimer: number | null = null

/**
 * 面板尺寸变化 → 请求远端改成同样大小（远端像素）
 *
 * 主机没定固定分辨率时默认跟随：远端按画面区的物理像素渲染，客户端就是 1:1
 * 直贴（不用缩放，最快也最清晰）。定了固定分辨率就尊重用户的设置，不跟随。
 */
function requestFollowSize() {
  // 合并：每次调用都把上一个待发请求推后，等尺寸稳下来再发一次
  if (followTimer != null) {
    window.clearTimeout(followTimer)
    followTimer = null
  }
  followTimer = window.setTimeout(() => {
    followTimer = null
    applyFollowSize()
  }, FOLLOW_SETTLE_MS)
}

/** 真正发起跟随请求（调用方已确认画面区尺寸稳定） */
function applyFollowSize() {
  const id = activeId.value
  if (!id) return
  const host = activeSession.value?.host
  if (!host || host.connType !== 'rdp') return
  // 固定分辨率优先：用户明确指定了尺寸就不动它
  if (host.rdpWidth && host.rdpHeight) return
  const backendId = backendIds.get(id)
  if (!backendId) return
  // 远端尺寸还没报上来（第一帧之前）先不动：这时还不知道远端现在多大，
  // 盲目请求只会让服务端把分辨率改来改去。
  const remote = remoteSize(id)
  if (!remote.width || !remote.height) return
  // 跟随目标 = **画面区的物理像素**
  //
  // 不能量画布：画布是「适应窗口」缩放后的结果，量它等于「按缩小后的画面
  // 再缩一次」，远端越跟越小（窗口变大后画面反而被放大，看着发虚）。
  // 也不能量窗口：窗口比画面区大（标题栏、页签栏、工具条面板都在画面区外）。
  const target = stagePixels()
  if (!target) return
  // 宏块对齐的口径与后端一致（`align_to_macroblock`）
  const w = alignMacroblock(target.width, 640, 7680)
  const h = alignMacroblock(target.height, 480, 4320)
  // 已经是这个尺寸就别再请求：否则「请求 → 远端变了 → 重新排版 → 再请求」
  // 会绕成死循环
  if (Math.abs(w - remote.width) <= 2 && Math.abs(h - remote.height) <= 2) return
  // **迟滞**：目标与远端差得不多就不动它。
  //
  // 为什么：服务端不支持会话内改分辨率时，换一次尺寸要断开重连一次（画面黑
  // 一两秒）。拖动窗口时尺寸是连续变的，每次都换 = 连成一片的重连风暴，
  // 画面反而像「不跟着变」。
  //
  // 差得不多时客户端拉伸显示即可：原生视图缩放比在 ±2% 内走最近邻
  // （无抖动、约 0.02ms），差一点点的拉伸肉眼看不出。等真的差得多了
  // （宽度或高度差过 6%）再换远端尺寸，换来长时间的 1:1 直贴。
  if (!followWorthChanging(w, h, remote.width, remote.height)) return
  void invoke('desktop_resize', {
    backendId,
    width: w,
    height: h,
    scaleFactor: host.rdpScale === 'match' ? Math.round(viewDpr() * 100) : 100,
  }).catch(() => {
    // 服务端不支持显示控制通道时静默忽略
  })
}

/**
 * 目标尺寸与当前远端尺寸差得够不够多（值得换一次远端分辨率）
 *
 * 阈值 6%：宽或高任一超过 6% 才换。低于这个比例时画面只是轻微拉伸，
 * 换远端尺寸要付一次重连的代价，不划算。
 */
function followWorthChanging(w: number, h: number, rw: number, rh: number) {
  if (!rw || !rh) return false
  return Math.abs(w - rw) > rw * 0.06 || Math.abs(h - rh) > rh * 0.06
}

/* ============================================================
 *  原生渲染视图：画面直接画进平台原生子视图
 * ============================================================ */
/** 原生渲染挂载失败过的会话：不再重试，走画布渲染 */
const nativeFailed = new Set<string>()

/**
 * 画布在视口里的矩形（CSS 像素，视口坐标）
 *
 * WebView2 的 CSS 视口按 devicePixelRatio 缩放：dpr=1.5 时 CSS 视口
 * 1707×1019、物理像素 2560×1528。所以这里的矩形是标准 CSS 像素，
 * 后端乘 dpr 换算成设备像素即可。
 */
function canvasRect(id: string) {
  const canvas = canvasEls.get(id)
  if (!canvas) return null
  const r = canvas.getBoundingClientRect()
  return { x: r.left, y: r.top, width: r.width, height: r.height }
}

/**
 * 挂上或更新原生渲染视图
 *
 * Windows 上挂的是**独立的顶层弹窗**（owner = 主窗口），不是主窗口的子窗口：
 * WebView2 是一条独立的 DirectComposition 合成链，兄弟窗口的 Z 序对它无效，
 * 画面画在子窗口上照样被盖住（见后端 `view/windows.rs` 的说明）。顶层弹窗
 * 不在那条合成链里，DWM 按普通窗口合成，owned 窗口天然排在 owner 之上。
 *
 * 所以 Windows 上画面**走原生视图**，前端画布只是兜底（原生视图挂不上、
 * 或浮层让位时才用）。
 */
async function syncNativeView(id: string) {
  if (nativeFailed.has(id)) return
  const rect = canvasRect(id)
  if (!rect || rect.width <= 0 || rect.height <= 0) {
    // 画布还没布局好（尺寸为 0）：不算失败，等下一次布局事件再试
    report('info', 'web.desktop.native_attach_skip', '原生视图挂载跳过：画布尺寸为 0', {
      session: id,
      rect: rect ? `${rect.width}x${rect.height}` : 'null',
    })
    return
  }
  const dpr = viewDpr()
  const mode = desktopScaleMode.value === 'actual' ? 'actual' : 'fit'
  // 远端尺寸还没报上来（第一帧之前）：此刻画布只是「铺满画面区」的占位矩形，
  // 跟真实画面不是一个宽高比。按它挂原生视图，画面会先被拉变形，等第一帧到了
  // 再跳回 1:1——用户看到的就是「画面出来 → 抖一下」。
  //
  // 等第一帧再挂（`watch(remoteSize)` 会回来调这里），一次到位。
  const remote = remoteSize(id)
  if (!isNative(id) && (!remote.width || !remote.height)) {
    report('info', 'web.desktop.native_attach_skip', '原生视图挂载跳过：远端尺寸未知', {
      session: id,
      rect: `${rect.width.toFixed(0)}x${rect.height.toFixed(0)}`,
    })
    return
  }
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
  // 让位中不抢焦点：焦点得留给浮层里的输入框（快速连接弹窗的搜索框）
  if (isNativeSuspended(activeId.value)) return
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
  // 先量 HUD 带与画面区：连接时要按画面区的物理像素请求远端分辨率
  // （量晚了第一帧已经到了，就得再改一次分辨率 → 服务端要重连一次）
  observeHud()
  publishStagePixels()
  // 面板为桌面会话登记 sink，并发起连接（与 TerminalPane 同职责）
  for (const s of desktopSessions.value) {
    attachDesktop(s.id, sink(s.id))
    attachDesktopSession(s.id)
  }
  // 画面区尺寸变化 → 重画（适应窗口模式）+ 同步原生视图的位置
  //
  // 盯的是 .dt-stage 而不是外层容器：工具条出现/消失、页签栏出现/消失、
  // 窗口缩放，改的都是画面区的高度——外层容器尺寸没变，盯它就收不到通知，
  // 原生视图会停在旧矩形上（画面挪了位置、工具条被旧矩形盖住）。
  resizeObs = new ResizeObserver(() => {
    for (const s of desktopSessions.value) {
      layoutCanvas(s.id)
      const surf = surfaces.get(s.id)
      if (surf) paint(s.id, surf)
    }
    const id = activeId.value
    if (id) void syncNativeView(id)
    // 画面区变了：先发布新尺寸（连接中的会话按新尺寸请求远端），
    // 再让已连上的会话把远端分辨率改成同样大小
    publishStagePixels()
    requestFollowSize()
  })
  if (stageEl.value) resizeObs.observe(stageEl.value)
  // 帧率角标：每秒读一次后端统计（画面左上角）
  fpsTimer = window.setInterval(() => {
    const id = activeId.value
    if (id) void refreshDesktopFps(id)
  }, 1000)
})

// 切走视图（首页 ↔ 工作台）：原生画面是**独立的顶层弹窗**，不随网页隐藏，
// 会浮在首页上面。切走时把它的矩形置零（后端据此隐藏），切回来再按真实矩形摆回。
watch(appView, v => {
  const id = activeId.value
  if (!id) return
  if (v !== 'workbench') {
    void updateNativeView(
      id,
      { x: 0, y: 0, width: 0, height: 0 },
      viewDpr(),
      desktopScaleMode.value === 'actual' ? 'actual' : 'fit',
    )
    return
  }
  void syncNativeView(id)
})

onUnmounted(() => {
  window.removeEventListener('blur', onWindowBlur)
  window.removeEventListener('keydown', onWindowKeyDown)
  window.removeEventListener('keyup', onWindowKeyUp)
  releaseHeldKeys()
  if (panelRenderTimer != null) {
    window.clearTimeout(panelRenderTimer)
    panelRenderTimer = null
  }
  if (followTimer != null) {
    window.clearTimeout(followTimer)
    followTimer = null
  }
  resizeObs?.disconnect()
  resizeObs = null
  hudObs?.disconnect()
  hudObs = null
  if (hudTimer != null) {
    window.clearTimeout(hudTimer)
    hudTimer = null
  }
  if (fpsTimer != null) {
    window.clearInterval(fpsTimer)
    fpsTimer = null
  }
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
    // 远端尺寸落定后（第一帧到达、或远端按跟随改过分辨率）再对齐一次：
    // 此刻画布才是按真实远端尺寸排过版的，量出来的才是画面区的实际大小
    requestFollowSize()
  },
)

// 后端会话就绪（拿到 backendId）后挂原生视图
watch(
  () => (activeId.value ? backendIds.get(activeId.value) : undefined),
  backendId => {
    const id = activeId.value
    if (!id || !backendId) return
    // 换了后端会话（重连）：上一次「挂不上」的结论对新会话不成立，
    // 清掉标记让它还能再挂一次。
    nativeFailed.delete(id)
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
  >
    <!-- 工具条面板：标签页条 / 画质 / 分辨率。
         落在**工具条那一行**里（同一个 30px 带，绝对定位），原生视图盖不住、
         也点得到；开合它不改画面区尺寸，所以桌面画面一像素都不动。

         代价是展开时盖住了工具条本身：每个面板末尾都有自己的 × 收起
         （标签页面板用它自己的收起按钮），不用回头去点工具条上的按钮。 -->
    <div class="dt-panel-host" :class="{ open: !!panelKind }">
      <DesktopTabStrip v-if="activeId && panelRender === 'tabs'" @close="panelKind = null" />
      <div v-else-if="activeId && panelRender === 'quality'" class="dt-panel">
        <span class="dt-chip-label">色深（改后需重连）</span>
        <button v-for="d in [16, 24, 32]" :key="d" class="dt-chip" :class="{ on: qualityState.depth === d }" @click="applyQuality({ rdpColorDepth: d })">{{ d }} 位</button>
        <span class="dt-chip-sep"></span>
        <span class="dt-chip-label">压缩（改后需重连）</span>
        <button class="dt-chip" :class="{ on: !qualityState.lossy }" @click="applyQuality({ rdpLossy: false })">高清(无损)</button>
        <button class="dt-chip" :class="{ on: qualityState.lossy }" @click="applyQuality({ rdpLossy: true })">均衡(有损)</button>
        <span class="dt-chip-sep"></span>
        <span class="dt-chip-label">远端界面缩放（改后需重连）</span>
        <button v-for="sc in SCALE_LEVELS" :key="sc" class="dt-chip" :class="{ on: qualityState.scale === String(sc) }" @click="applyQuality({ rdpScale: String(sc) })">{{ sc }}%</button>
        <span class="dt-chip-sep"></span>
        <button class="dt-chip dt-chip-x" title="收起画质面板" @click="panelKind = null">×</button>
      </div>
      <div v-else-if="activeId && panelRender === 'resolution'" class="dt-panel">
        <span class="dt-chip-label">远端分辨率</span>
        <!-- 跟随画面区 = 按画面区的实际物理像素请求远端尺寸（默认档位）；
             其余为固定尺寸（固定时远端按该尺寸渲染，客户端缩放显示） -->
        <button class="dt-chip" :class="{ on: resolutionState.follow }" @click="applyResolution(undefined, undefined)">跟随画面区</button>
        <button
          v-for="[w, h] in RESOLUTIONS"
          :key="w + 'x' + h"
          class="dt-chip"
          :class="{
            on: !resolutionState.follow
              && resolutionState.width === alignedResolution(w, h)[0]
              && resolutionState.height === alignedResolution(w, h)[1],
          }"
          @click="applyResolution(w, h)"
        >
          {{ w }}×{{ h }}
        </button>
        <span class="dt-chip-sep"></span>
        <button class="dt-chip dt-chip-x" title="收起分辨率面板" @click="panelKind = null">×</button>
      </div>
    </div>

    <!-- 画面区：悬浮工具条（顶部）与画面。
         工具条整条都在画面矩形之外：原生渲染视图是 webview 的兄弟视图、盖在其上，
         画面矩形里的网页元素既会被画面盖住、也收不到点击（原生层会吞掉画面
         矩形内的鼠标事件）。画面区顶部让出一条 HUD 带，工具条与帧率角标住在
         这一条里，画面从这条带下方开始。 -->
    <div
      ref="stageEl"
      class="dt-stage"
      @mousemove="onStageMouseMove"
      @mouseleave="onStageMouseLeave"
    >
      <!-- 悬浮工具条：默认藏着，鼠标靠近画面顶部唤出；钉住后常驻 -->
      <div
        v-if="activeId"
        ref="hudEl"
        class="dt-hud"
        :class="{ show: hudVisible, 'has-fps': desktopFpsBadge && !!fpsText }"
        @mouseenter="hudHover = true"
        @mouseleave="hudHover = false"
        @mousemove="showHud"
      >
        <span class="dt-proto">{{ activeInfo?.protocol ?? '桌面' }}</span>
        <span class="dt-size">{{ activeSize.width }}×{{ activeSize.height }}</span>
        <span v-if="rttText" class="dt-rtt" title="服务端自报的网络往返延迟">{{ rttText }}</span>
        <span v-if="activeInfo && !activeInfo.encrypted" class="dt-warn" title="该连接未加密，建议改用 SSH 隧道">
          未加密
        </span>
        <!-- 安全序列（对标 motty 的 Ctrl+Alt+Del）：VNC 没有 -->
        <button v-if="isRdp" title="向远端发送 Ctrl+Alt+Del（安全序列）" @click="sendCtrlAltDel">
          Ctrl+Alt+Del
        </button>
        <button
          :title="desktopScaleMode === 'fit'
            ? '切换为 1:1'
            : (oneToOneDegraded ? '切换为适应窗口（远端分辨率比窗口大，1:1 已按适应窗口显示）' : '切换为适应窗口')"
          @click="toggleScale"
        >
          {{ desktopScaleMode === 'fit' ? '适应' : '1:1' }}
        </button>
        <!-- 远端分辨率：display control 通道，VNC 没有 -->
        <button v-if="isRdp" :class="{ on: panelKind === 'resolution' }" title="远端分辨率（display control）" @click="togglePanel('resolution')">分辨率</button>
        <button :class="{ on: panelKind === 'quality' }" title="画质：色深 / 压缩 / 远端界面缩放（改后需重连）" @click="togglePanel('quality')">画质</button>
        <!-- 标签页入口：在工具条下补一条同款标签条（切换 / 重命名 / 关闭） -->
        <button :class="{ on: panelKind === 'tabs' }" title="标签页：切换 / 重命名 / 关闭" @click="togglePanel('tabs')">标签页</button>
        <!-- 全屏：整个应用窗口全屏（F11 退出） -->
        <button :title="desktopWindowFullscreen ? '退出全屏（F11）' : '整个应用窗口全屏（F11 退出）'" @click="toggleWindowFullscreen">
          {{ desktopWindowFullscreen ? '退出全屏' : '全屏' }}
        </button>
        <!-- 释放键鼠：交给本机用（本地快捷键、复制粘贴），再点一次交还远端 -->
        <button
          :class="{ on: inputReleased, 'dt-release': true }"
          :title="inputReleased ? '键鼠已释放给本机，点此交还远端' : '把键鼠交给本机（本地快捷键、复制粘贴）'"
          :aria-label="inputReleased ? '键鼠已释放给本机，点此交还远端' : '把键鼠交给本机'"
          :aria-pressed="inputReleased"
          @click="toggleInputRelease"
        >
          <!-- 键盘 + 鼠标：这个按钮管的是「键鼠」两样，不是一个图标能说清的 -->
          <svg
            width="17"
            height="17"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <rect x="1.5" y="8" width="12" height="8" rx="1.5" />
            <path d="M4.5 13.5h6" />
            <rect x="16.5" y="7" width="6" height="10" rx="3" />
            <path d="M19.5 10.5v2.5" />
          </svg>
          <span class="dt-release-label">键鼠</span>
        </button>
        <!-- 剪贴板：VNC 是一次性的两个按钮；RDP 是「共享剪贴板」状态。
             共享后远端复制的内容直接落在本机剪贴板、本机复制的文件自动推给远端，
             一次性按钮没有意义，换成一个说明状态的按钮。 -->
        <button
          v-if="isRdp"
          :class="{ on: rdpClipShared }"
          title="RDP 共享剪贴板：远端复制的文本与文件直接落在本机剪贴板，本机复制的文件可在远端粘贴"
          @click="explainRdpClipboard"
        >剪贴板共享</button>
        <button v-else :class="{ on: clipSync }" title="把远端剪贴板复制到本机" @click="toggleClipSync">剪贴板</button>
        <button v-if="!isRdp" title="把本机剪贴板送到远端" @click="pushClipboard">送出</button>
        <!-- 帧率 / 带宽角标开关：角标画在画面左上角 -->
        <button :class="{ on: desktopFpsBadge }" title="画面左上角的实时帧率与带宽" @click="toggleFpsBadge">FPS</button>
        <!-- 钉住：工具条常驻，不再自动隐藏 -->
        <button :class="{ on: desktopToolbarPinned }" title="钉住工具条（不再自动隐藏）" @click="togglePin">钉住</button>
        <button class="danger" title="断开连接" @click="disconnect(activeId)">断开</button>
      </div>

      <!-- 帧率 / 带宽角标：画面左上角（默认打开，工具条里可关）。
           帧率口径：远端每秒重绘并上屏的帧数；画面静止时显示「静止」。
           带宽口径：会话链路的真实上下行流量（最近三秒平均）。 -->
      <div
        v-if="activeId && desktopFpsBadge && fpsText"
        class="dt-fps"
        title="画面帧率与链路带宽：帧率为远端每秒重绘并上屏的帧数（静止时显示「静止」）；↓ 下行 = 远端画面，↑ 上行 = 键鼠与刷新请求"
      >{{ fpsText }}</div>
      <!-- 连接过程卡片（对标 motty 的连接卡片）：
           连接中显示阶段轨道与每段耗时，失败时顶上失败面板。 -->
      <div v-if="traceCard" class="dt-trace" :class="{ failed: traceCard.state === 'failed' }">
        <div class="dt-trace-head">
          <span class="dt-trace-name">{{ activeSession?.alias || activeSession?.host.id }}</span>
          <span class="dt-trace-addr">{{ activeSession?.host.ip }}:{{ activeSession?.host.port }}</span>
        </div>

        <!-- 失败面板：哪一段失败、为什么 -->
        <div v-if="traceCard.state === 'failed'" class="dt-trace-fail">
          <span class="dt-trace-fail-mark">!</span>
          <div class="dt-trace-fail-body">
            <p class="dt-trace-fail-title">连接失败</p>
            <p class="dt-trace-fail-reason">{{ traceCard.error || '未知原因' }}</p>
            <p v-if="failedStageTitle" class="dt-trace-fail-where">失败于「{{ failedStageTitle }}」</p>
          </div>
        </div>

        <!-- 阶段轨道 -->
        <div class="dt-trace-rail">
          <template v-for="(s, i) in traceCard.stages" :key="s.key">
            <span class="dt-trace-dot" :class="s.state"></span>
            <span
              v-if="i < traceCard.stages.length - 1"
              class="dt-trace-link"
              :class="{ on: s.state === 'done' }"
            ></span>
          </template>
        </div>

        <!-- 各阶段明细 -->
        <ul class="dt-trace-steps">
          <li v-for="s in traceCard.stages" :key="s.key" :class="s.state">
            <span class="dt-trace-step-title">{{ s.title }}</span>
            <span class="dt-trace-step-ms">{{ fmtMs(stageMs(s, traceCard)) }}</span>
            <!-- 失败原因已经在上面的失败面板里说过了，这一行不再重复 -->
            <span v-if="s.detail && s.state !== 'failed'" class="dt-trace-step-detail">{{ s.detail }}</span>
          </li>
        </ul>

        <div class="dt-trace-foot">
          <span>{{ traceFootText }}</span>
          <span class="dt-trace-elapsed">已用时 {{ fmtElapsed(traceTotalMs) }}</span>
        </div>
      </div>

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
        @input="onImeInput"
      >
      <div v-if="!desktopSessions.length" class="dt-empty">
        <p class="dt-empty-title">没有远程桌面会话</p>
        <p class="dt-empty-hint">在主机列表里新建一台 VNC / RDP 主机即可。</p>
      </div>
      <!-- 连接失败时走连接卡片（里面带失败面板与各段耗时），
           没走过连接过程就断开（例如连上后掉线）的走这里 -->
      <div v-if="activeOffline && !traceCard" class="dt-offline">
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
  /* 与终端面板同位：占工作区里标签栏以下的剩余空间。
     原来写 height:100%，会比终端面板高出标签栏那一行（36px），
     底部被工作区的 overflow:hidden 裁掉——画面看着比终端矮一截。 */
  flex: 1;
  min-height: 0;
  background: #0f1115;
}

/* 悬浮工具条：浮在画面区顶部（默认藏着，鼠标靠近唤出，可钉住）。
   整条都在画面矩形之外——原生视图盖在 webview 之上，压在画面上的控件
   既看不见也点不到。 */
.dt-hud {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  z-index: 4;
  display: flex;
  align-items: center;
  gap: 6px;
  height: 30px;
  padding: 0 10px;
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
  background: rgba(20, 24, 32, 0.92);
  color: #d8dee9;
  font-size: 12px;
  /* 收起时不挪画面：只用透明度与位移淡出，位置始终不变。
     缓动用 macOS 那条曲线（起步快、尾巴长），比线性顺眼。 */
  opacity: 0;
  pointer-events: none;
  transform: translateY(-6px);
  transition:
    opacity 0.18s cubic-bezier(0.32, 0.72, 0, 1),
    transform 0.18s cubic-bezier(0.32, 0.72, 0, 1);
  overflow-x: auto;
  overflow-y: hidden;
  white-space: nowrap;
}

.dt-hud.show {
  opacity: 1;
  pointer-events: auto;
  transform: translateY(0);
}

/* 横向滚动条不占高度：工具条高度固定 30px，画面让出的高度才不会变 */
.dt-hud::-webkit-scrollbar {
  height: 0;
  width: 0;
}

/* 帧率角标在左上角：工具条要给角标让出位置 */
.dt-hud.has-fps {
  padding-left: 86px;
}

.dt-hud button {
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

/* 「释放键鼠」按钮：图标 + 文字排一行
   （之前那个 SVG 没给尺寸，塌成 0 宽，按钮只剩一圈边框，像个空壳） */
.dt-hud button.dt-release {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 0 7px 0 6px;
}

.dt-hud button.dt-release svg {
  flex: none;
  display: block;
}

.dt-hud .dt-release-label {
  line-height: 1;
}

.dt-hud button:hover {
  background: rgba(255, 255, 255, 0.14);
}

.dt-hud button.on {
  border-color: #2f9e6e;
  color: #7ee2ac;
}

.dt-hud button.danger:hover {
  border-color: #d9534f;
  color: #ff9d9a;
}

/* 帧率角标：画面左上角（默认打开，工具条里可关） */
.dt-fps {
  position: absolute;
  top: 3px;
  left: 8px;
  z-index: 3;
  padding: 1px 6px;
  border: 1px solid rgba(255, 255, 255, 0.14);
  border-radius: 4px;
  background: rgba(15, 17, 21, 0.75);
  color: #7ee2ac;
  font-size: 11px;
  font-variant-numeric: tabular-nums;
  /* 角标只是仪表：不挡鼠标，也不许选中 */
  pointer-events: none;
  user-select: none;
  -webkit-user-select: none;
}

/* 工具条面板的容器：**落在工具条那一行里**（同一个 30px 带），不占画面区空间。
   面板高度（30px）与 HUD 带高度（30px）相等，所以开合面板时画面区尺寸
   一像素都不变——桌面画面也就不动。

   与「把面板摆在画面区上方、让画面区让出这一行」相比：
   - 好：画面不动、不缩放，也不触发跟随请求（远端分辨率一次都不改）；
   - 代价：面板展开时盖住工具条本身，所以每个面板都要有自己的关闭入口
     （画质 / 分辨率面板末尾那个 ×，标签页面板用自己的收起按钮）。

   展开用高度过渡：面板从 0 长到 30px，在工具条那一行里「展开」，
   画面完全不受影响。 */
.dt-panel-host {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  z-index: 5;
  max-height: 0;
  overflow: hidden;
  transition: max-height 0.22s cubic-bezier(0.32, 0.72, 0, 1);
}

.dt-panel-host.open {
  max-height: 32px;
}

/* 面板内容跟着淡入（略滞后于高度展开，避免字先亮出来再长开） */
.dt-panel-host > * {
  opacity: 0;
  transition: opacity 0.14s ease 0.05s;
}

.dt-panel-host.open > * {
  opacity: 1;
}

/* 工具条面板（画质 / 分辨率）：与标签条同一机制，落在画面矩形之外 */
.dt-panel {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 6px;
  height: 30px;
  padding: 0 10px;
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
  background: rgba(20, 24, 32, 0.82);
  color: #d8dee9;
  font-size: 12px;
  overflow-x: auto;
  overflow-y: hidden;
}

.dt-panel::-webkit-scrollbar {
  height: 0;
  width: 0;
}

.dt-chip-label {
  flex-shrink: 0;
  font-size: 11px;
  color: #9aa4b2;
}

.dt-chip {
  flex: 0 0 auto;
  height: 22px;
  padding: 0 10px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.06);
  color: inherit;
  font-size: 12px;
  white-space: nowrap;
  cursor: pointer;
  transition: background-color 0.15s, border-color 0.15s, color 0.15s;
}

.dt-chip:hover {
  background: rgba(255, 255, 255, 0.14);
}

.dt-chip.on {
  color: #7ee2ac;
  border-color: #2f9e6e;
  background: rgba(255, 255, 255, 0.1);
}

.dt-chip-sep {
  flex-shrink: 0;
  width: 1px;
  height: 14px;
  margin: 0 2px;
  background: rgba(255, 255, 255, 0.14);
}

/* 面板自己的收起按钮：面板盖住了工具条，回头点工具条上的按钮点不到，
   所以在行的最右端留一个 ×（`margin-left: auto` 把它推到行尾）。 */
.dt-chip-x {
  margin-left: auto;
  padding: 0 8px;
  font-size: 14px;
  line-height: 1;
  color: #9aa4b2;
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
  /* 画面裁剪在画面区内：1:1 下画布可能比画面区大，不能让它溢到工具条上 */
  overflow: hidden;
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

/* ---------- 连接过程卡片（对标 motty 的连接卡片） ----------
   配色跟画面区走（.desktop-wrap 是固定深色，不跟应用主题）：
   画面区本来就是一块「屏幕」，卡片用同一套深色才不会在浅色主题下突兀。 */

.dt-trace {
  position: absolute;
  /* 居中摆在画面区里：连接中画面还是空的，卡片就是这段时间的全部内容 */
  left: 50%;
  top: 50%;
  transform: translate(-50%, -50%);
  width: min(440px, calc(100% - 48px));
  max-height: calc(100% - 32px);
  overflow: auto;
  padding: 16px 18px 12px;
  border-radius: 14px;
  border: 1px solid rgba(255, 255, 255, 0.12);
  background: rgba(20, 24, 32, 0.96);
  box-shadow: 0 12px 32px rgba(0, 0, 0, 0.45);
  color: #d8dee9;
  /* 进场：淡入 + 轻微上浮（macOS 那种「浮起来」的感觉）。
     幅度要小——卡片是盖在画面上的，位移大了会看出它在动。 */
  animation: dt-trace-in 0.24s cubic-bezier(0.32, 0.72, 0, 1) both;
}

@keyframes dt-trace-in {
  from {
    opacity: 0;
    transform: translate(-50%, calc(-50% + 10px)) scale(0.98);
  }
  to {
    opacity: 1;
    transform: translate(-50%, -50%) scale(1);
  }
}

.dt-trace-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 12px;
}

.dt-trace-name {
  font-size: 14px;
  font-weight: 600;
  color: #eef2f7;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.dt-trace-addr {
  font-size: 12px;
  color: #9aa4b2;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

/* 失败面板 */
.dt-trace-fail {
  display: flex;
  gap: 10px;
  padding: 10px 12px;
  margin-bottom: 12px;
  border-radius: 10px;
  border: 1px solid rgba(217, 83, 79, 0.4);
  background: rgba(217, 83, 79, 0.12);
}

.dt-trace-fail-mark {
  flex: 0 0 auto;
  width: 18px;
  height: 18px;
  margin-top: 1px;
  border-radius: 50%;
  background: #d9534f;
  color: #fff;
  font-size: 12px;
  font-weight: 700;
  line-height: 18px;
  text-align: center;
}

.dt-trace-fail-body {
  min-width: 0;
}

.dt-trace-fail-title {
  margin: 0 0 2px;
  font-size: 13px;
  font-weight: 600;
  color: #ff9d9a;
}

.dt-trace-fail-reason {
  margin: 0;
  font-size: 12px;
  line-height: 17px;
  color: #e6ebf2;
  word-break: break-word;
}

.dt-trace-fail-where {
  margin: 4px 0 0;
  font-size: 11px;
  color: #9aa4b2;
}

/* 阶段轨道：一串圆点，走过的那段连线点亮 */
.dt-trace-rail {
  display: flex;
  align-items: center;
  margin: 4px 2px 12px;
}

.dt-trace-dot {
  flex: 0 0 auto;
  width: 9px;
  height: 9px;
  border-radius: 50%;
  border: 1px solid rgba(255, 255, 255, 0.22);
  background: transparent;
}

.dt-trace-dot.done {
  border-color: rgb(var(--accent-rgb));
  background: rgb(var(--accent-rgb));
}

.dt-trace-dot.active {
  /* 进行中：空心 + 一圈呼吸的晕，和「已完成」的实心点区分开 */
  border-color: rgb(var(--accent-rgb));
  background: transparent;
  animation: dt-trace-pulse 1.2s ease-in-out infinite;
}

.dt-trace-dot.failed {
  border-color: #d9534f;
  background: #d9534f;
}

.dt-trace-link {
  flex: 1 1 auto;
  height: 2px;
  margin: 0 5px;
  background: rgba(255, 255, 255, 0.16);
}

.dt-trace-link.on {
  background: rgb(var(--accent-rgb));
}

@keyframes dt-trace-pulse {
  0%, 100% { box-shadow: 0 0 0 0 rgba(var(--accent-rgb), 0.5); }
  50% { box-shadow: 0 0 0 4px rgba(var(--accent-rgb), 0); }
}

/* 阶段明细 */
.dt-trace-steps {
  list-style: none;
  margin: 0;
  padding: 0;
}

.dt-trace-steps li {
  display: flex;
  align-items: baseline;
  gap: 8px;
  padding: 4px 0;
  font-size: 12px;
  color: #9aa4b2;
  border-top: 1px solid rgba(255, 255, 255, 0.07);
}

.dt-trace-steps li:first-child {
  border-top: none;
}

.dt-trace-step-title {
  flex: 0 0 auto;
  color: #d8dee9;
}

.dt-trace-steps li.pending .dt-trace-step-title {
  color: #7b8696;
}

.dt-trace-steps li.failed .dt-trace-step-title {
  color: #ff9d9a;
}

.dt-trace-step-ms {
  flex: 0 0 auto;
  margin-left: auto;
  font-variant-numeric: tabular-nums;
  color: #9aa4b2;
}

.dt-trace-step-detail {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: #6d7889;
}

.dt-trace-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-top: 10px;
  padding-top: 8px;
  border-top: 1px solid rgba(255, 255, 255, 0.07);
  font-size: 11px;
  color: #9aa4b2;
}

.dt-trace-elapsed {
  font-variant-numeric: tabular-nums;
  color: #c3ccd9;
}
</style>
