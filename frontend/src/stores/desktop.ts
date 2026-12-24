/**
 * 远程桌面（VNC / RDP）会话的前端状态。
 *
 * 与终端会话共用同一个会话列表与标签栏（`stores/session.ts`），区别只在
 * 渲染器：桌面会话由 `DesktopPane.vue` 的画布渲染，而不是 xterm。
 *
 * 画面帧走既有二进制帧协议（1 字节类型 + 4 字节长度）：
 * - 0x0B Desktop：脏矩形 + RGBA 像素（后端在画布路径上已从 BGRA 换好）
 * - 0x0C DesktopInfo：协议/远端名/是否加密/尺寸
 * - 0x0D DesktopClipboard：远端剪贴板文本
 */

import { invoke } from '@tauri-apps/api/core'
import { reactive, ref, watch } from 'vue'
import { report } from './applog'
import { onConfigLoad, patchUiState } from './appConfig'

/** 后端帧类型（与 src-tauri/src/ssh/frame.rs 对应） */
export const FRAME_DESKTOP = 0x0b
export const FRAME_DESKTOP_INFO = 0x0c
export const FRAME_DESKTOP_CLIPBOARD = 0x0d
export const FRAME_DESKTOP_RTT = 0x0e
export const FRAME_DESKTOP_POINTER = 0x0f
/** 远端发来的剪贴板文件（RDP 共享剪贴板） */
export const FRAME_DESKTOP_CLIPBOARDFILES = 0x10
/** 连接过程轨迹（分段握手的耗时） */
export const FRAME_DESKTOP_TRACE = 0x11

/* ============================================================
 *  画面帧率角标与悬浮工具条偏好
 *
 *  帧率来自后端的吐帧节奏（原生渲染与画布渲染共用同一来源，数字含义一致），
 *  前端每秒读一次，画在画面左上角的角标上。
 *
 *  角标开关与工具条钉住状态存在 ui_state 节里：重启后仍是用户上次的选择。
 * ============================================================ */

/** 会话 id → 画面帧率（帧/秒） */
export const desktopFps = reactive(new Map<string, number>())

/** 会话 id → 链路带宽（字节/秒）：下行 = 远端画面，上行 = 键鼠/刷新请求 */
export const desktopTraffic = reactive(new Map<string, { rxBps: number; txBps: number }>())

/** 帧率角标开关（默认打开） */
export const desktopFpsBadge = ref(true)

/** 桌面工具条钉住状态（默认不钉：鼠标靠近画面顶部才显示） */
export const desktopToolbarPinned = ref(false)

/** 读一次后端指标（画面帧率 + 链路带宽） */
export async function refreshDesktopFps(id: string) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  try {
    const res = await invoke<{ fps: number; rxBps?: number; txBps?: number }>('desktop_stats', { backendId })
    desktopFps.set(id, res?.fps ?? 0)
    desktopTraffic.set(id, { rxBps: res?.rxBps ?? 0, txBps: res?.txBps ?? 0 })
  } catch {
    // 后端没有这个命令（旧版本）时角标留 0，不影响画面
    desktopFps.set(id, 0)
    desktopTraffic.set(id, { rxBps: 0, txBps: 0 })
  }
}

/** 帧率角标开关：切一次就落盘 */
export function setDesktopFpsBadge(on: boolean) {
  desktopFpsBadge.value = on
  patchUiState({ desktopFpsBadge: on })
}

/** 工具条钉住状态：切一次就落盘 */
export function setDesktopToolbarPinned(on: boolean) {
  desktopToolbarPinned.value = on
  patchUiState({ desktopToolbarPinned: on })
}

// 从 ui_state 恢复两个开关（老配置里没有这两个键时保持默认）
onConfigLoad(snap => {
  const ui = snap.uiState as Record<string, unknown>
  if (typeof ui.desktopFpsBadge === 'boolean') desktopFpsBadge.value = ui.desktopFpsBadge
  if (typeof ui.desktopToolbarPinned === 'boolean') desktopToolbarPinned.value = ui.desktopToolbarPinned
})

/** 会话信息（后端 DesktopInfo） */
export interface DesktopInfo {
  protocol: string
  name: string
  encrypted: boolean
  width: number
  height: number
}

/** 前端 → 后端输入事件（与后端 DesktopInput 对应） */
export type DesktopInputEvent =
  | { type: 'pointer'; x: number; y: number; buttons: number }
  | { type: 'wheel'; x: number; y: number; dx: number; dy: number }
  /** 按键：code = 物理键（KeyA / ShiftLeft），key = 产生的字符（A / Shift） */
  | { type: 'key'; code: string; key: string; down: boolean }
  | { type: 'text'; text: string }

/**
 * 脏块上限（对标 motty `internal/desktop/frame.go` 的 `maxDirty = 16`）。
 *
 * 碎更新（几百个小矩形）会把脏块列表撑爆，逐块 putImageData 又慢；
 * 超过上限就把全部并成一个包围盒：多拷一点像素，但列表长度有界。
 */
const MAX_DIRTY = 16

/**
 * 记一块变化区域（对标 motty 的 `Frame.mark`）。
 *
 * 规则与 motty 一致：列表没到上限就各记各的；到了上限就全部并成**一个包围盒**。
 */
function markDirty(
  list: Array<{ x: number; y: number; w: number; h: number }>,
  r: { x: number; y: number; w: number; h: number },
) {
  if (list.length < MAX_DIRTY) {
    list.push(r)
    return
  }
  let minX = r.x
  let minY = r.y
  let maxX = r.x + r.w
  let maxY = r.y + r.h
  for (const o of list) {
    if (o.x < minX) minX = o.x
    if (o.y < minY) minY = o.y
    if (o.x + o.w > maxX) maxX = o.x + o.w
    if (o.y + o.h > maxY) maxY = o.y + o.h
  }
  list.length = 0
  list.push({ x: minX, y: minY, w: maxX - minX, h: maxY - minY })
}

/**
 * 收帧侧吞吐统计（每 5 秒上报一次）。
 *
 * 帧通道是二进制还是 JSON 数字数组，从这里一眼能看出来：
 * `ArrayBuffer` 走的是原始字节通道（`InvokeResponseBody::Raw`），
 * `number[]` 说明还在走 JSON 序列化，2.6MB 一帧会变成约 10MB 文本。
 */
const recvStats = new Map<string, { frames: number; bytes: number; copyMs: number; rects: number; applied: number; covered: number; at: number }>()

/** 上报收帧吞吐 */
function reportRecvStats(
  id: string,
  payload: Uint8Array,
  copyMs: number,
  rects: number,
  applied: number,
  covered: number,
) {
  const now = performance.now()
  let s = recvStats.get(id)
  if (!s) {
    s = { frames: 0, bytes: 0, copyMs: 0, rects: 0, applied: 0, covered: 0, at: now }
    recvStats.set(id, s)
  }
  s.frames += 1
  s.bytes += payload.length
  s.copyMs += copyMs
  s.rects += rects
  s.applied += applied
  s.covered += covered
  const elapsed = now - s.at
  if (elapsed < 5000) return
  const secs = elapsed / 1000
  report('info', 'web.desktop.recv', '桌面帧接收吞吐', {
    channel: payload.constructor?.name ?? 'unknown',
    frames: s.frames,
    fps: Math.round((s.frames / secs) * 10) / 10,
    mbPerSec: Math.round((s.bytes / secs / 1024 / 1024) * 100) / 100,
    avgCopyMs: Math.round((s.copyMs / s.frames) * 100) / 100,
    avgRects: Math.round((s.rects / s.frames) * 10) / 10,
    // 矩形数 vs 实际应用的矩形数：两者不等说明载荷被截断（画面只画了一半）
    avgApplied: Math.round((s.applied / s.frames) * 10) / 10,
    avgCoveredPx: Math.round(s.covered / s.frames),
  })
  recvStats.set(id, { frames: 0, bytes: 0, copyMs: 0, rects: 0, applied: 0, covered: 0, at: now })
}

/** 每会话的画面缓冲：远端分辨率的 ImageData（RGBA）与脏矩形应用 */
export interface DesktopSurface {
  width: number
  height: number
  /** ImageData 缓冲（远端原生分辨率） */
  image: ImageData | null
  /** 已接收的帧数（诊断用） */
  frames: number
  /**
   * 尚未上屏的变化块（远端像素坐标）
   *
   * 上屏时只贴这些块：整幅 putImageData 每帧要拷 1280×800×4 = 4MB，
   * 几十帧每秒就是几百 MB 的内存拷贝，WebView 主线程直接被拖垮。
   */
  dirty: Array<{ x: number; y: number; w: number; h: number }>
}

/** 会话 id → 画面缓冲 */
export const surfaces = reactive(new Map<string, DesktopSurface>())

/** 会话 id → 后端会话 id */
export const backendIds = reactive(new Map<string, string>())

/** 会话 id → 会话信息 */
export const infos = reactive(new Map<string, DesktopInfo>())

/** 远端剪贴板文本（会话 id → 文本） */
export const remoteClipboards = reactive(new Map<string, string>())

/**
 * 剪贴板文件批次（会话 id → 文件名 + 递增序号 + 方向）
 *
 * seq 用来识别「又来了一批」：同名文件重复传输时 names 一样，只看名字不会再次提示。
 * direction：`remote` = 远端复制到本机；`local` = 本机拖进画面（远端可粘贴）。
 */
export const remoteClipFiles = reactive(
  new Map<string, { names: string[]; seq: number; direction: 'remote' | 'local' }>(),
)

/* ============================================================
 *  连接过程轨迹
 *
 *  后端把一次连接的握手拆成若干阶段（连接服务器 / 加密与认证 / 远端桌面尺寸 /
 *  能力协商与激活 / 首帧画面），每结束一段就推一次**全量**快照过来。
 *  前端不必自己拼状态：丢一帧也只是少刷一次，不会算错。
 * ============================================================ */

/** 单个阶段的状态 */
export type TraceStageState = 'pending' | 'active' | 'done' | 'failed'

/** 一个阶段的快照 */
export interface ConnectTraceStage {
  key: string
  title: string
  state: TraceStageState
  /** 阶段开始的时刻（相对连接开始，毫秒） */
  startedAtMs: number | null
  /** 已完成阶段的耗时（毫秒） */
  ms: number | null
  /** 补充说明（协议细节、失败原因） */
  detail: string
}

/** 整条连接的快照 */
export interface ConnectTrace {
  stages: ConnectTraceStage[]
  /** 进行中 / 已连上 / 失败 */
  state: 'running' | 'done' | 'failed'
  /** 总耗时（毫秒） */
  totalMs: number
  /** 失败原因 */
  error: string | null
  /** 失败发生在哪个阶段 */
  failedStage: string | null
  /** 第几次尝试（剪贴板降级会重连一次） */
  attempt: number
  /**
   * 快照到达本机的时刻（performance.now 口径）
   *
   * 「进行中」那一段要显示活的秒数：快照只在阶段切换时推，后端给不出
   * 段内实时耗时，前端自己用本机时钟往后接。
   */
  receivedAt: number
}

/** 会话 id → 连接过程轨迹 */
export const connectTraces = reactive(new Map<string, ConnectTrace>())

/**
 * 处理连接轨迹帧
 *
 * payload 为 JSON：`{stages, state, totalMs, error, failedStage, attempt}`。
 */
export function applyDesktopTrace(id: string, payload: Uint8Array) {
  try {
    const data = JSON.parse(textDecoder.decode(payload)) as Omit<ConnectTrace, 'receivedAt'>
    if (!data || !Array.isArray(data.stages)) return
    connectTraces.set(id, { ...data, receivedAt: performance.now() })
    // 上报每段握手耗时：连接慢的时候，日志里能直接看出卡在哪一段
    report('info', 'web.desktop.connect_trace', '桌面连接过程', {
      state: data.state,
      totalMs: data.totalMs,
      attempt: data.attempt,
      failedStage: data.failedStage ?? null,
      error: data.error ?? null,
      stages: data.stages.map(s => `${s.title}:${s.state}:${s.ms ?? '-'}`).join(' '),
    })
  } catch {
    // 单帧解析失败不影响连接本身
  }
}

/** 画面帧 sink（会话 id → 回调）：帧解码后交给渲染器 */
type FrameSink = (info: DesktopInfo | null, surface: DesktopSurface) => void
const sinks = new Map<string, FrameSink>()

const textDecoder = new TextDecoder()

/** 登记渲染 sink（面板挂载时调用） */
export function attachDesktop(id: string, sink: FrameSink) {
  sinks.set(id, sink)
}

/** 注销渲染 sink */
export function unattachDesktop(id: string) {
  sinks.delete(id)
}

/** 清理某会话的全部状态 */
export function clearDesktop(id: string) {
  surfaces.delete(id)
  backendIds.delete(id)
  infos.delete(id)
  remoteClipboards.delete(id)
  remoteClipFiles.delete(id)
  connectTraces.delete(id)
  nativeViews.delete(id)
  desktopFps.delete(id)
  desktopTraffic.delete(id)
  // 原生视图的「让位中」标记与上次上报的矩形：会话重连后它们都过期了。
  // 残留的让位标记会让画布上屏继续早退（画面停在最后一帧）。
  suspendedViews.delete(id)
  lastNativeRects.delete(id)
}

/**
 * 应用一帧画面更新。
 *
 * payload 布局：`[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16`
 * + 各矩形像素（RGBA，行紧排）。
 */
export function applyDesktopFrame(id: string, payload: Uint8Array) {
  if (payload.length < 6) return
  const view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength)
  const width = view.getUint16(0)
  const height = view.getUint16(2)
  const rectCount = view.getUint16(4)
  let off = 6
  const rects: Array<{ x: number; y: number; w: number; h: number }> = []
  for (let i = 0; i < rectCount; i++) {
    rects.push({
      x: view.getUint16(off),
      y: view.getUint16(off + 2),
      w: view.getUint16(off + 4),
      h: view.getUint16(off + 6),
    })
    off += 8
  }
  let surface = surfaces.get(id)
  if (!surface || surface.width !== width || surface.height !== height) {
    const image = new ImageData(width, height)
    // 新建的缓冲先铺成不透明黑：远端还没送到的区域若留成透明，
    // 画布上就会透出系统壁纸（蓝底），看着像远端画面发灰/半透明
    for (let i = 3; i < image.data.length; i += 4) {
      image.data[i] = 255
    }
    surface = {
      width,
      height,
      image,
      frames: 0,
      dirty: [],
    }
    surfaces.set(id, surface)
  }
  const image = surface.image
  if (!image) return
  const data = image.data
  const copyStart = performance.now()
  let covered = 0
  let applied = 0
  for (const r of rects) {
    const need = r.w * r.h * 4
    if (off + need > payload.length) break
    // 逐行拷贝：矩形宽度与画面宽度不一致时不能整块贴
    // alpha 由后端保证不透明（转 RGBA 时定死 0xff），
    // 这里不再逐像素补 alpha——省掉一整趟对每个像素的额外写入
    for (let row = 0; row < r.h; row++) {
      const src = off + row * r.w * 4
      const dst = ((r.y + row) * width + r.x) * 4
      data.set(payload.subarray(src, src + r.w * 4), dst)
    }
    off += need
    applied++
    covered += r.w * r.h
    // 记下这块变化，上屏时只贴这些块（对标 motty 的脏块列表 + 上限合并）
    markDirty(surface.dirty, r)
  }
  surface.frames++
  if (surface.frames === 1) {
    // 首帧：把矩形清单报上去，核对「服务端给的矩形」与「我们画上去的」是否一致
    report('info', 'web.desktop.first_frame', '桌面首帧矩形清单', {
      size: `${width}x${height}`,
      rectCount: rects.length,
      applied,
      coveredPx: covered,
      firstRects: rects.slice(0, 8).map(r => `${r.x},${r.y},${r.w}x${r.h}`).join(' '),
    })
  }
  reportRecvStats(id, payload, performance.now() - copyStart, rects.length, applied, covered)
  const sink = sinks.get(id)
  if (sink) sink(infos.get(id) ?? null, surface)
}

/** 处理会话信息帧 */
export function applyDesktopInfo(id: string, payload: Uint8Array) {
  try {
    const info = JSON.parse(textDecoder.decode(payload)) as DesktopInfo
    infos.set(id, info)
    const sink = sinks.get(id)
    const surface = surfaces.get(id)
    if (sink) sink(info, surface ?? { width: info.width, height: info.height, image: null, frames: 0, dirty: [] })
  } catch {
    // 单帧解析失败不影响渲染
  }
}

/** 处理远端剪贴板帧 */
export function applyDesktopClipboard(id: string, payload: Uint8Array) {
  remoteClipboards.set(id, textDecoder.decode(payload))
}

/**
 * 处理剪贴板文件帧
 *
 * payload 为 JSON `{"names":["a.txt"],"seq":1,"direction":"remote"|"local"}`。
 * direction 缺省按 `remote`（旧版后端只发远端来的文件）。
 */
export function applyDesktopClipboardFiles(id: string, payload: Uint8Array) {
  try {
    const data = JSON.parse(textDecoder.decode(payload)) as {
      names?: string[]
      seq?: number
      direction?: string
    }
    const names = Array.isArray(data.names) ? data.names.filter(n => typeof n === 'string') : []
    if (!names.length) return
    const direction = data.direction === 'local' ? 'local' : 'remote'
    remoteClipFiles.set(id, { names, seq: data.seq ?? 0, direction })
  } catch {
    // 单帧解析失败不影响会话
  }
}

/** 送输入事件到后端 */
export async function sendDesktopInput(id: string, ev: DesktopInputEvent) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  // 让位中（浮层压着画面）：原生视图退场后鼠标事件落到网页上，
  // 这时不能再往远端发输入，否则远端光标会在浮层底下乱跑
  if (suspendedViews.get(id)) return
  try {
    await invoke('desktop_input', { backendId, input: ev })
  } catch (e) {
    console.warn('桌面输入发送失败:', e)
  }
}

/** 设置远端剪贴板（本地 → 远端） */
export async function setRemoteClipboard(id: string, text: string) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  try {
    await invoke('desktop_set_clipboard', { backendId, text })
  } catch (e) {
    console.warn('远端剪贴板设置失败:', e)
  }
}

/** 关闭后端桌面会话 */
export async function closeDesktop(id: string) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  backendIds.delete(id)
  try {
    await invoke('desktop_disconnect', { backendId })
  } catch (e) {
    console.warn('关闭桌面会话失败:', e)
  }
}

/* ============================================================
 *  原生渲染视图：画面直接画进平台原生子视图，绕开 WebView 画布
 * ============================================================ */

/** 原生渲染视图状态 */
export interface NativeViewState {
  /** 是否真的用上了原生渲染（false 表示回退到画布渲染） */
  native: boolean
  /** 滚轮是否由原生层处理（Windows 的滚轮走焦点窗口，只能由前端补发） */
  nativeWheel: boolean
}

/** 会话 id → 原生渲染状态 */
export const nativeViews = reactive(new Map<string, NativeViewState>())

/* ============================================================
 *  浮层让位：原生视图退场，网页浮层才看得见、点得到
 *
 *  原生渲染视图是 webview 之上的兄弟视图，画面矩形内的网页浮层（菜单、
 *  模态框）会被它盖住，也收不到点击——原生层会吞掉画面矩形内的鼠标事件。
 *  有浮层时让原生视图退场：后端把画布矩形置零 → 隐藏视图并放行鼠标事件；
 *  退场前最后一帧送到前端画到画布上，画面位置留一张静止画面，不至于空白。
 * ============================================================ */

/** 会话 id → 原生视图是否让位中 */
const suspendedViews = reactive(new Map<string, boolean>())

/** 会话 id → 最近一次上报给后端的画布矩形（复位时用） */
const lastNativeRects = reactive(
  new Map<string, { rect: CanvasRect; dpr: number; mode: 'fit' | 'actual' }>(),
)

/** 原生视图是否让位中 */
export function isNativeSuspended(id: string): boolean {
  return suspendedViews.get(id) === true
}

/** 让位 / 复位某个会话的原生视图 */
export async function setNativeViewSuspended(id: string, on: boolean) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  suspendedViews.set(id, on)
  try {
    if (on) {
      await invoke('desktop_view_suspend', { backendId, suspended: true })
      return
    }
    const last = lastNativeRects.get(id)
    if (!last) return
    await invoke('desktop_view_update', {
      backendId,
      payload: { rect: last.rect, dpr: last.dpr, mode: last.mode },
    })
  } catch (e) {
    console.warn('原生视图让位/复位失败:', e)
  }
}

/** 是否有浮层压在画面上 */
export const overlayActive = ref(false)

/**
 * 浮层探测：看页面上有没有遮罩或菜单
 *
 * 全应用的模态框统一用 `.mask show` 遮罩、右键菜单用 `.ctx-menu`，都挂在
 * body 下。用一个观察器盯着 DOM，浮层出现/消失都能发现——比逐个组件登记更
 * 可靠：新加的弹窗不用记得登记，也不会出现「关了没销账、原生视图永远退场」。
 */
let overlayObserver: MutationObserver | null = null

function refreshOverlayState() {
  const has = document.querySelector('.mask.show, .ctx-menu') !== null
  if (has === overlayActive.value) return
  overlayActive.value = has
}

/** 安装浮层探测（应用启动时调一次） */
export function initOverlayWatcher() {
  if (overlayObserver) return
  overlayObserver = new MutationObserver(refreshOverlayState)
  overlayObserver.observe(document.body, { childList: true, subtree: true })
  refreshOverlayState()
}

// 浮层出现 / 消失 → 原生视图让位 / 复位
watch(overlayActive, on => {
  for (const [id, st] of nativeViews) {
    if (!st.native) continue
    void setNativeViewSuspended(id, on)
  }
})

/** 画布矩形（CSS 像素，视口坐标） */
export interface CanvasRect {
  x: number
  y: number
  width: number
  height: number
}

/**
 * 挂载原生渲染视图
 *
 * 返回三态：
 * - `ok`：原生视图已挂上，画面走平台原生子视图；
 * - `skip`：后端会话还没就绪（backendId 未到位），稍后重试——**不算失败**；
 * - `fail`：真的挂不上，回退画布渲染。
 */
export async function attachNativeView(
  id: string,
  rect: CanvasRect,
  dpr: number,
  mode: 'fit' | 'actual',
): Promise<'ok' | 'skip' | 'fail'> {
  const backendId = backendIds.get(id)
  if (!backendId) return 'skip'
  try {
    const res = await invoke<NativeViewState>('desktop_view_attach', {
      backendId,
      payload: { rect, dpr, mode },
    })
    nativeViews.set(id, res)
    // 记下矩形：让位结束后要按真实矩形把原生视图放回来
    lastNativeRects.set(id, { rect, dpr, mode })
    return res.native ? 'ok' : 'fail'
  } catch (e) {
    console.warn('挂载原生渲染视图失败，改用画布渲染:', e)
    // 画布兜底比原生渲染慢一个数量级：上报到应用日志，便于排查「画面很卡」
    report('error', 'web.desktop.native_attach_failed', '挂载原生渲染视图失败，改用画布渲染', {
      error: String(e),
    })
    nativeViews.set(id, { native: false, nativeWheel: false })
    return 'fail'
  }
}

/** 更新原生渲染视图的几何 */
export async function updateNativeView(
  id: string,
  rect: CanvasRect,
  dpr: number,
  mode: 'fit' | 'actual',
) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  // 记下矩形：让位结束后要按真实矩形把原生视图放回来
  lastNativeRects.set(id, { rect, dpr, mode })
  try {
    await invoke('desktop_view_update', {
      backendId,
      payload: { rect, dpr, mode },
    })
  } catch (e) {
    console.warn('更新原生渲染视图失败:', e)
  }
}

/** 摘下原生渲染视图 */
export async function detachNativeView(id: string) {
  const backendId = backendIds.get(id)
  if (!backendId) return
  nativeViews.delete(id)
  suspendedViews.delete(id)
  lastNativeRects.delete(id)
  try {
    await invoke('desktop_view_detach', { backendId })
  } catch (e) {
    console.warn('摘下原生渲染视图失败:', e)
  }
}

/** 缩放模式：适应窗口 / 1:1 */
export const desktopScaleMode = ref<'fit' | 'actual'>('fit')

/**
 * 画面区（.dt-stage）的物理像素尺寸：宽 × 高。
 *
 * 远端分辨率按它请求（设计文档 §13.4「跟随画面区的物理像素」）：
 * 远端分辨率 == 画面区物理像素时，客户端就是 1:1 直贴——一个远端像素占一个
 * 物理像素，不用缩放，既最清晰也最省时间（实测 HALFTONE 整幅缩放 28ms，
 * 1:1 直贴 0.04ms）。
 *
 * DesktopPane 在画面区尺寸变化时更新它；没有画面区（面板还没挂载）时为 null，
 * 连接退回按窗口尺寸请求。
 */
export const desktopStagePixels = ref<{ width: number; height: number } | null>(null)

/**
 * 远端分辨率按 H.264 宏块（16×16）对齐。
 *
 * 后端连接与改分辨率两条路都是这个口径（`align_to_macroblock`）：不对齐时
 * 服务端要把画面补到整宏块再解码裁掉，多出来的那圈会让画面边缘错位。
 * 前端算跟随目标时用同一个口径，才能判断「已经是这个尺寸了，别再请求」。
 */
export function alignMacroblock(value: number, min: number, max: number): number {
  const clamped = Math.min(max, Math.max(min, Math.round(value)))
  return Math.max(16, Math.floor(clamped / 16) * 16)
}

/** 链路延迟（毫秒）：RDP 服务端自报的网络特征 */
export const desktopRtt = reactive(new Map<string, number>())

/** 远端指针形状：kind 0=系统默认 1=隐藏 2=位图（RGBA 像素 + 热点） */
export interface DesktopPointer {
  kind: 0 | 1 | 2
  width: number
  height: number
  hotspotX: number
  hotspotY: number
  /** kind=2 时的 RGBA 像素 */
  pixels?: Uint8ClampedArray
}

export const desktopPointers = reactive(new Map<string, DesktopPointer>())

/** 处理链路延迟帧（payload 为 JSON {"ms": 23}） */
export function applyDesktopRtt(id: string, payload: Uint8Array) {
  try {
    const v = JSON.parse(textDecoder.decode(payload)) as { ms?: number }
    if (typeof v.ms === 'number') desktopRtt.set(id, v.ms)
  } catch {
    // 单帧解析失败不影响画面
  }
}

/** 处理指针形状帧 */
export function applyDesktopPointer(id: string, payload: Uint8Array) {
  if (payload.length < 9) return
  const view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength)
  const kind = view.getUint8(0)
  const width = view.getUint16(1)
  const height = view.getUint16(3)
  const hotspotX = view.getUint16(5)
  const hotspotY = view.getUint16(7)
  let pixels: Uint8ClampedArray | undefined
  if (kind === 2) {
    const n = width * height * 4
    if (payload.length >= 9 + n) {
      pixels = new Uint8ClampedArray(payload.subarray(9, 9 + n))
    }
  }
  desktopPointers.set(id, { kind: kind as 0 | 1 | 2, width, height, hotspotX, hotspotY, pixels })
}
