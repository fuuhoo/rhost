/**
 * 远程桌面（VNC / RDP）会话的前端状态。
 *
 * 与终端会话共用同一个会话列表与标签栏（`stores/session.ts`），区别只在
 * 渲染器：桌面会话由 `DesktopPane.vue` 的画布渲染，而不是 xterm。
 *
 * 画面帧走既有二进制帧协议（1 字节类型 + 4 字节长度）：
 * - 0x0B Desktop：脏矩形 + BGRA 像素
 * - 0x0C DesktopInfo：协议/远端名/是否加密/尺寸
 * - 0x0D DesktopClipboard：远端剪贴板文本
 */

import { invoke } from '@tauri-apps/api/core'
import { reactive, ref } from 'vue'

/** 后端帧类型（与 src-tauri/src/ssh/frame.rs 对应） */
export const FRAME_DESKTOP = 0x0b
export const FRAME_DESKTOP_INFO = 0x0c
export const FRAME_DESKTOP_CLIPBOARD = 0x0d
export const FRAME_DESKTOP_RTT = 0x0e
export const FRAME_DESKTOP_POINTER = 0x0f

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

/** 每会话的画面缓冲：远端分辨率的 ImageData（BGRA）与脏矩形应用 */
export interface DesktopSurface {
  width: number
  height: number
  /** ImageData 缓冲（远端原生分辨率） */
  image: ImageData | null
  /** 已接收的帧数（诊断用） */
  frames: number
}

/** 会话 id → 画面缓冲 */
export const surfaces = reactive(new Map<string, DesktopSurface>())

/** 会话 id → 后端会话 id */
export const backendIds = reactive(new Map<string, string>())

/** 会话 id → 会话信息 */
export const infos = reactive(new Map<string, DesktopInfo>())

/** 远端剪贴板文本（会话 id → 文本） */
export const remoteClipboards = reactive(new Map<string, string>())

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
  nativeViews.delete(id)
}

/**
 * 应用一帧画面更新。
 *
 * payload 布局：`[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16`
 * + 各矩形像素（BGRA，行紧排）。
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
    }
    surfaces.set(id, surface)
  }
  const image = surface.image
  if (!image) return
  const data = image.data
  for (const r of rects) {
    const need = r.w * r.h * 4
    if (off + need > payload.length) break
    // 逐行拷贝：矩形宽度与画面宽度不一致时不能整块贴
    for (let row = 0; row < r.h; row++) {
      const src = off + row * r.w * 4
      const dst = ((r.y + row) * width + r.x) * 4
      data.set(payload.subarray(src, src + r.w * 4), dst)
      // alpha 强制不透明：部分服务端在 32 位色里给的是 0，
      // 直接贴会整幅透明（画面看着是空的）
      for (let i = 3; i < r.w * 4; i += 4) {
        data[dst + i] = 255
      }
    }
    off += need
  }
  surface.frames++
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
    if (sink) sink(info, surface ?? { width: info.width, height: info.height, image: null, frames: 0 })
  } catch {
    // 单帧解析失败不影响渲染
  }
}

/** 处理远端剪贴板帧 */
export function applyDesktopClipboard(id: string, payload: Uint8Array) {
  remoteClipboards.set(id, textDecoder.decode(payload))
}

/** 送输入事件到后端 */
export async function sendDesktopInput(id: string, ev: DesktopInputEvent) {
  const backendId = backendIds.get(id)
  if (!backendId) return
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

/** 画布矩形（CSS 像素，视口坐标） */
export interface CanvasRect {
  x: number
  y: number
  width: number
  height: number
}

/** 挂载原生渲染视图 */
export async function attachNativeView(
  id: string,
  rect: CanvasRect,
  dpr: number,
  mode: 'fit' | 'actual',
): Promise<boolean> {
  const backendId = backendIds.get(id)
  if (!backendId) return false
  try {
    const res = await invoke<NativeViewState>('desktop_view_attach', {
      backendId,
      payload: { rect, dpr, mode },
    })
    nativeViews.set(id, res)
    return res.native
  } catch (e) {
    console.warn('挂载原生渲染视图失败，改用画布渲染:', e)
    nativeViews.set(id, { native: false, nativeWheel: false })
    return false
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
  try {
    await invoke('desktop_view_detach', { backendId })
  } catch (e) {
    console.warn('摘下原生渲染视图失败:', e)
  }
}

/** 缩放模式：适应窗口 / 1:1 */
export const desktopScaleMode = ref<'fit' | 'actual'>('fit')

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
