import { computed, reactive, ref, shallowRef, triggerRef, watch } from 'vue'
import { Channel, invoke } from '@tauri-apps/api/core'
import type { Host } from '../types'
import { hosts, setHostOs, updateHost } from './hosts'
import { resolveJumpChain, type JumpChainHop } from './jumps'
import {
  applyDesktopClipboard, applyDesktopClipboardFiles, applyDesktopFrame, applyDesktopInfo,
  applyDesktopPointer, applyDesktopRtt, applyDesktopTrace, backendIds, clearDesktop,
  connectTraces, desktopStagePixels, FRAME_DESKTOP, FRAME_DESKTOP_CLIPBOARD,
  FRAME_DESKTOP_CLIPBOARDFILES, FRAME_DESKTOP_INFO, FRAME_DESKTOP_POINTER,
  FRAME_DESKTOP_RTT, FRAME_DESKTOP_TRACE,
} from './desktop'
import { savedSettings, termPalette } from './settings'
import { hexToSgr, type TermPalette } from '../lib/termThemes'
import { clearSessionTunnels, handleTunnelFrame, restoreOnReconnect, startSavedOnConnect, tunnelSnapshots } from './tunnels'
import { isTauri } from '../lib/tauri'
import { onConfigLoad, patchUiState } from './appConfig'
import { promptCredentials, promptPassword } from '../composables/usePasswordPrompt'
import { confirmHostKey, parseHostKeyError } from '../composables/useHostKeyPrompt'
import { toast } from '../composables/useToast'
import { forgetSudo } from '../lib/toolboxSudo'
import { report } from './applog'

export type SessionState = 'idle' | 'connecting' | 'online' | 'reconnecting' | 'offline'
export type AppView = 'home' | 'workbench'

export interface Session {
  /** 前端本地会话 id（uuid，非主机 id；同一主机复用同一会话） */
  id: string
  host: Host
  state: SessionState
  startedAt: number
  /** 后端 SSH 会话 id（connect_ssh 返回的 uuid）；未连接/已断开为 undefined */
  backendId?: string
  /** 断线/失败原因（仅离线/重连浮层展示，绝不写入终端缓冲以保留断线前画面）；在线为 '' */
  disconnectReason: string
  /** 下次自动重连尝试的 epoch 毫秒（浮层倒计时用）；无等待为 null */
  retryAt: number | null
  /** 建连成功序号：每次成功自增，TerminalPane 监听后 term.reset() 清空旧画面，
   *  让全新 PTY 从干净 shell 提示符开始 */
  resetSeq: number
  /** 标签自定义别名；空字符串表示无别名，UI 回落展示 host.id */
  alias: string
}

/** 是否远程桌面会话（VNC / RDP）：渲染器不同（画布而非 xterm），连接命令也不同 */
export function isDesktopSession(s: Session): boolean {
  return isDesktopHost(s.host)
}

/** 是否远程桌面主机（按连接类型判定） */
export function isDesktopHost(host: { connType?: string }): boolean {
  return host.connType === 'vnc' || host.connType === 'rdp'
}

export const appView = ref<AppView>('home')
/** 快速连接弹窗（标签栏「+」入口）：浮在工作台之上，选完即关，不占用页签 */
export const showQuickConnect = ref(false)
export const sessions = ref<Session[]>([])
/** 终端会话（SSH）：由 TerminalPane 渲染 xterm；桌面会话由 DesktopPane 渲染画布 */
export const terminalSessions = computed(() => sessions.value.filter(s => !isDesktopSession(s)))
export const activeSessionId = ref<string | null>(null)

export const activeSession = computed(
  () => sessions.value.find(s => s.id === activeSessionId.value) ?? null,
)
export const activeHost = computed(() => activeSession.value?.host ?? null)
export const connected = computed(() => activeSession.value?.state === 'online')

/**
 * 工具箱独立窗口专用：用主窗口注入的会话信息造一条「影子会话」。
 *
 * 独立窗口是另一个 Webview，拿不到主窗口的 sessions 数组，但工具箱只从
 * activeSession / activeHost 读 backendId 与主机名，真正的采集命令都按 backendId
 * 打到后端那条 SSH 会话上。所以这里只填展示与命令参数需要的字段：不建连、
 * 不落盘、不进历史，也不参与主机列表的任何逻辑。
 */
export function adoptDetachedSession(meta: {
  backendId: string
  label: string
  user: string
  port: number
  host: string
}) {
  const host: Host = {
    id: `${meta.user}@${meta.host}:${meta.port}`,
    user: meta.user,
    ip: meta.host,
    port: meta.port,
    os: '',
    color: 'green',
    label: meta.label,
    tag: '',
    status: 'online',
    lat: null,
    cpu: '',
    mem: '',
    uptime: '',
    group: '',
  }
  const shadow: Session = {
    id: `detached-${meta.backendId}`,
    host,
    state: 'online',
    startedAt: Date.now(),
    backendId: meta.backendId,
    disconnectReason: '',
    retryAt: null,
    resetSeq: 0,
    alias: '',
  }
  sessions.value = [shadow]
  activeSessionId.value = shadow.id
}

/* ---- Dock / 面板 UI 状态 ---- */

/** 左栏监控面板显隐（仅工作台）；折叠时宽度保留，展开无缝恢复 */
export const monitorVisible = ref(true)
/** 左栏监控面板宽度（px），拖拽右缘调整 */
export const monitorWidth = ref(300)
export const MONITOR_MIN_W = 240
export const MONITOR_MAX_W = 560

/** Dock 展开高度（px）；折叠态下该值保留，展开时无缝恢复 */
export const dockHeight = ref(286)
export const DOCK_DEFAULT_HEIGHT = 286

/* ---- 工作区布局持久化：app_config.json ui_state 节（全局使用习惯，不绑会话） ---- */

const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null)
const bool = (v: unknown, dflt: boolean) => (typeof v === 'boolean' ? v : dflt)

/** 右侧面板显隐（全局共享：首页折叠→工作台也折叠）；false 时仅常驻右侧图标栏 */
export const rightPanelVisible = ref(true)
/** 右侧面板当前页签：hosts = 工作台主机列表 / 首页历史会话，ai = AI 助手 */
export const rightPanelTab = ref<'hosts' | 'ai'>('hosts')
/** 右侧面板宽度（px）；拖拽左缘调整，普通模式夹取 280~动态上限 */
export const rightPanelWidth = ref(320)
/** 右侧面板专注模式：占满主区（隐藏中央内容），用于沉浸式 AI 对话 */
export const rightPanelMaximized = ref(false)
export const dockCollapsed = ref(false)
export const dockVisible = ref(true)
/** Dock 当前激活页签 */
export const dockTab = ref<'sftp' | 'log' | 'tunnel' | 'jump'>('sftp')

/* ---- 历史会话（首页右栏展示，用于快速重连） ---- */
export interface RecentConnection {
  hostId: string
  /** 主机全名（Host.id；Host.label 是两字母徽标缩写，仅用于卡片图标） */
  name: string
  ip: string
  port: number
  user: string
  connectedAt: number
}
export const recentConnections = ref<RecentConnection[]>([])
/** SFTP 双栏左侧（本地）宽度占比；夹取 0.2~0.8 */
export const sftpLocalRatio = ref(0.5)
/** 「文件」页左侧远程目录树宽度（px）；拖拽右缘调整，夹取 132~420 */
export const sftpTreeWidth = ref(200)
/** 「文件」页列表/网格视图（本地与远程两栏共用） */
export const sftpViewMode = ref<'list' | 'grid'>('list')

/* ---- 历史会话操作 ---- */

/** 添加或更新一条历史会话记录，并截断到设置上限 */
export function addRecentConnection(s: Session) {
  // 外部连接不进历史：堡垒机每次点击都会拉起新链接，历史记录既无意义也泄露地址
  if (isExternalSession(s)) return
  const entry: RecentConnection = {
    hostId: s.host.id,
    name: s.host.id,
    ip: s.host.ip,
    port: s.host.port,
    user: s.host.user,
    connectedAt: Date.now(),
  }
  const idx = recentConnections.value.findIndex(r => r.hostId === s.host.id)
  if (idx >= 0) recentConnections.value.splice(idx, 1)
  recentConnections.value.unshift(entry)
  const limit = savedSettings.recentConnectionsLimit
  if (recentConnections.value.length > limit) {
    recentConnections.value = recentConnections.value.slice(0, limit)
  }
  patchUiState({ recentConnections: recentConnections.value })
}

/** 从 ui_state hydrate 历史会话；兼容旧版 label 字段（曾误存两字母徽标缩写），统一迁移为 name */
function hydrateRecentConnections(list: unknown) {
  if (!Array.isArray(list)) return
  recentConnections.value = list
    .filter((r): r is RecentConnection & { label?: string } =>
      r && typeof r.hostId === 'string' && typeof r.connectedAt === 'number',
    )
    .map(r => ({ ...r, name: r.name ?? r.label ?? r.ip }))
}
/** hydrate 当次的批量赋值不回写（watch flush sync 同步拦截） */
let layoutHydrated = false

onConfigLoad(snap => {
  const ui = snap.uiState
  layoutHydrated = false
  const savedDockH = num(ui.dockHeight)
  if (savedDockH !== null) dockHeight.value = savedDockH // 视口级 clamp 由 DockPanel 挂载时完成
  // 旧字段 inspectorVisible 一次性映射为 rightPanelVisible（兼容老配置，下次落盘即清除）
  const rpVisible = ui.rightPanelVisible !== undefined ? ui.rightPanelVisible : ui.inspectorVisible
  // 默认展开：右栏内容已从「监控」换成「主机列表」，收起会让常用入口消失
  rightPanelVisible.value = bool(rpVisible, true)
  // 页签改名 monitor → hosts（旧值 'monitor' 自然落入 hosts 分支）
  rightPanelTab.value = ui.rightPanelTab === 'ai' ? 'ai' : 'hosts'
  const savedRpWidth = num(ui.rightPanelWidth)
  rightPanelWidth.value = savedRpWidth !== null ? Math.min(800, Math.max(280, savedRpWidth)) : 320
  rightPanelMaximized.value = bool(ui.rightPanelMaximized, false)
  monitorVisible.value = bool(ui.monitorVisible, true)
  const savedMonitorW = num(ui.monitorWidth)
  monitorWidth.value = savedMonitorW !== null
    ? Math.min(MONITOR_MAX_W, Math.max(MONITOR_MIN_W, savedMonitorW))
    : 300
  hydrateRecentConnections(ui.recentConnections)
  dockCollapsed.value = bool(ui.dockCollapsed, false)
  dockVisible.value = bool(ui.dockVisible, true)
  dockTab.value = ui.dockTab === 'log' || ui.dockTab === 'sftp' || ui.dockTab === 'tunnel' || ui.dockTab === 'jump' ? ui.dockTab : 'sftp'
  const savedRatio = num(ui.sftpLocalRatio)
  sftpLocalRatio.value =
    savedRatio !== null ? Math.min(0.8, Math.max(0.2, savedRatio)) : 0.5
  const savedTreeW = num(ui.sftpTreeWidth)
  sftpTreeWidth.value =
    savedTreeW !== null ? Math.min(420, Math.max(132, savedTreeW)) : 200
  sftpViewMode.value = ui.sftpViewMode === 'grid' ? 'grid' : 'list'
  layoutHydrated = true
})

/** 状态变化经 ui_state 合并写落盘（patchUiState 内部 300ms 防抖合并连续变更） */
watch(
  [rightPanelVisible, rightPanelTab, rightPanelWidth, rightPanelMaximized, dockVisible, dockCollapsed, dockTab, dockHeight, sftpLocalRatio,
   sftpTreeWidth, sftpViewMode, monitorVisible, monitorWidth],
  () => {
    if (!isTauri || !layoutHydrated) return
    patchUiState({
      rightPanelVisible: rightPanelVisible.value,
      rightPanelTab: rightPanelTab.value,
      rightPanelWidth: rightPanelWidth.value,
      rightPanelMaximized: rightPanelMaximized.value,
      dockVisible: dockVisible.value,
      dockCollapsed: dockCollapsed.value,
      dockTab: dockTab.value,
      dockHeight: dockHeight.value,
      sftpLocalRatio: sftpLocalRatio.value,
      sftpTreeWidth: sftpTreeWidth.value,
      sftpViewMode: sftpViewMode.value,
      monitorVisible: monitorVisible.value,
      monitorWidth: monitorWidth.value,
    })
  },
  { flush: 'sync' },
)

/** 打开底部面板（取消折叠并显示，可指定页签） */
export function openDock(tab?: 'sftp' | 'log' | 'tunnel') {
  dockCollapsed.value = false
  dockVisible.value = true
  if (tab) dockTab.value = tab
}

/**
 * sftp:// 外部连接专用布局：这类会话没有 PTY，终端区留空没有意义，
 * 让底部面板顶替终端占满工作区（折叠时仍回到常规布局）。
 */
export const sftpFillActive = computed(
  () => activeSession.value?.host.external === 'sftp' && !dockCollapsed.value,
)

export function toggleDock() {
  dockVisible.value = !dockVisible.value
}

/** 关闭底部面板（隐藏，可通过顶部工具栏重新打开） */
export function closeDock() {
  dockVisible.value = false
}

/* ---- 远程桌面：全屏 ---- */

/**
 * 全屏 = 整个应用窗口全屏（Tauri 原生窗口全屏）：只有用户点按钮或按 F11 才切。
 *
 * 界面布局不变：标签栏、右栏、状态栏都还在，多标签照常切。
 *
 * 之前还有两档，都已经去掉：
 * - 「铺满窗口」：窗口不动，但把页签/右栏/状态栏全藏起来给画面腾地方。
 *   它会把标签栏一起藏掉，桌面会话就成了关不掉的死角（切不了标签、
 *   重命名不了、也关不掉），而且没有任何退路；
 * - 「连上 RDP 自动铺满」：同一问题的自动版。
 *
 * 现在桌面会话与 SSH 会话完全一样：占终端那块位置，标签栏常驻，多标签可切。
 */
export const desktopWindowFullscreen = ref(false)

/**
 * 全屏时是否该隐藏标题栏与标签栏。
 *
 * 只有**活动会话是远程桌面**时才隐藏：桌面会话全屏是为了让画面占满整屏，
 * 它有悬浮工具条和 F11 两条退路。而 SSH 等终端会话没有那个悬浮工具条，
 * F11 的处理也只在 DesktopPane 里——一旦把标题栏藏掉，用户在终端会话全屏后
 * 就再也够不到工具箱（Docker / 防火墙 / 端口 / 网络…），只剩一条走不通的退路。
 *
 * 窗口全屏本身与会话类型无关（macOS 的绿绿灯、系统手势都能进），所以这个
 * 判定必须看活动会话，不能只看窗口状态。
 */
export const hideChromeWhenFullscreen = computed(() => {
  const s = activeSession.value
  return desktopWindowFullscreen.value && !!s && isDesktopSession(s)
})

/** 切换系统全屏（原生窗口全屏） */
export async function setDesktopWindowFullscreen(on: boolean) {
  if (desktopWindowFullscreen.value === on) return
  if (!isTauri) {
    desktopWindowFullscreen.value = on
    return
  }
  try {
    const { getCurrentWindow } = await import('@tauri-apps/api/window')
    await getCurrentWindow().setFullscreen(on)
    // 原生切换成功后才改界面状态：否则窗口没全屏、界面却按全屏布局，
    // 会出现「标题栏没了但窗口还是窗口大小」的错位
    desktopWindowFullscreen.value = on
    report('info', 'web.desktop.window_fullscreen', '远程桌面系统全屏切换', { on })
  } catch (e) {
    // 控制台看不到：上报到应用日志，便于排查「全屏没生效」
    report('warn', 'web.desktop.window_fullscreen_failed', '切换系统全屏失败', { error: String(e) })
  }
}

/**
 * 同步原生窗口的真实全屏状态
 *
 * 用户可以用系统手势退出全屏（macOS 的 Esc、绿绿灯），那一下不经过我们的
 * 按钮：界面状态必须跟真实窗口状态对齐，否则会出现「窗口已经退出全屏，
 * 标题栏和标签栏还藏着」——界面把退路藏没了，又没有按钮可以点。
 */
let fsUnlisten: (() => void) | null = null

/** 安装全屏状态同步（应用启动时调一次） */
export async function initFullscreenWatcher() {
  if (fsUnlisten || !isTauri) return
  try {
    const { getCurrentWindow } = await import('@tauri-apps/api/window')
    const w = getCurrentWindow()
    const sync = async () => {
      try {
        const on = await w.isFullscreen()
        if (desktopWindowFullscreen.value !== on) desktopWindowFullscreen.value = on
      } catch {
        // 窗口已销毁：忽略
      }
    }
    await sync()
    fsUnlisten = await w.onResized(sync)
  } catch (e) {
    console.warn('全屏状态同步失败:', e)
  }
}

/**
 * 桌面会话不再是活动会话（或已断开）时退出全屏。
 *
 * 否则用户会困在一块全屏画面里，没有退路。
 */
watch(
  () => {
    const s = activeSession.value
    return s ? `${s.id}|${s.state}` : ''
  },
  () => {
    const s = activeSession.value
    const gone = !s || !isDesktopSession(s) || s.state === 'offline' || s.state === 'idle'
    if (gone && desktopWindowFullscreen.value) {
      void setDesktopWindowFullscreen(false)
    }
  },
)

/** TerminalPane 监听此计数触发重连 */
export const reconnectTick = ref(0)

/** DockPanel 监听此计数唤起日志搜索 */
export const searchTick = ref(0)

/* ============================================================
 * 二进制帧协议（与后端 ssh/frame.rs 对应）
 * 1 字节类型 + 4 字节大端长度 + payload
 * ============================================================ */
const FRAME_DATA = 0x01 // PTY 原始输出
const FRAME_EXIT = 0x02 // 会话结束（payload 为可选原因文本）
const FRAME_ERROR = 0x03 // 会话内部错误
const FRAME_MOTD = 0x04 // MOTD 状态面板指令数组（JSON，先于一切 PTY 数据到达）
const FRAME_HOST_INFO = 0x05 // 主机静态信息（JSON HostInfo，连接时一次，先于 PTY 数据）
const FRAME_METRICS = 0x06 // 主机动态指标（JSON Metrics，周期推送）
const FRAME_RTT = 0x07     // 链路 RTT（JSON {"ms": 23}，建连即测 + 30s 周期）
const FRAME_CWD = 0x08     // Shell 当前工作目录（绝对路径文本，PTY cd 后后端上报）
const FRAME_ALGO = 0x09    // SSH 协商算法（JSON AlgoInfo，建连时一次，先于 PTY 数据）
const FRAME_TUNNEL = 0x0A  // 端口转发状态（JSON {"tunnels":[TunnelStatus]}，跃迁即时推/计数流量 1s 节流）

/** Exit 帧 payload 解析结果：reason 为展示文本，lost=true 表示连接意外丢失（可自动重连） */
interface ExitInfo {
  reason: string
  lost: boolean
}

/** 解析 0x02 Exit 帧。新后端 payload 为 JSON {"reason","lost"}；
 *  兼容旧版纯文本协议：空文本（Eof/Close）视为连接丢失，非空文本（退出状态/信号）视为正常退出 */
function parseExit(payload: Uint8Array): ExitInfo {
  const text = textDecoder.decode(payload)
  if (text.startsWith('{')) {
    try {
      const o = JSON.parse(text) as { reason?: unknown; lost?: unknown }
      return {
        reason: typeof o.reason === 'string' ? o.reason : '',
        lost: o.lost === true,
      }
    } catch {
      // 损坏 JSON 按文本规则回退
    }
  }
  return { reason: text, lost: text === '' }
}

/** 主机静态信息（与后端 metrics::HostInfo 字段对应，snake_case 保紧凑） */
export interface HostInfoData {
  os: string
  distro: string
  kernel: string
  arch: string
  cpu_model: string
  cores: number
  timezone: string
  uptime: string
  iface: string
  ip: string
  procfs: boolean
}

/** 每会话静态主机信息（连接到达后存入，关闭会话时清理；断线保留最后一帧） */
const hostInfoMap = reactive(new Map<string, HostInfoData>())
export const activeHostInfo = computed<HostInfoData | null>(
  () => (activeSessionId.value && hostInfoMap.get(activeSessionId.value)) || null,
)

/** SSH 握手真实协商算法（与后端 Algo 帧 JSON 对应，snake_case） */
export interface AlgoInfoData {
  /** 服务器主机密钥算法标准名（如 ssh-ed25519） */
  host_key: string
  /** 对称加密算法标准名（如 aes256-gcm@openssh.com） */
  cipher: string
  /** PTY 终端类型（我方申请值，如 xterm-256color） */
  term: string
  /** 终端字符编码（xterm.js 恒为 UTF-8） */
  enc: string
}

/** 每会话协商算法（建连时一帧；独立 Map 存放，避免污染连接持久化字段） */
const algoMap = reactive(new Map<string, AlgoInfoData>())
export const activeAlgo = computed<AlgoInfoData | null>(
  () => (activeSessionId.value && algoMap.get(activeSessionId.value)) || null,
)

/** 活动会话当前终端尺寸（列×行，xterm fit 实时更新；未挂载终端为 null） */
export const activeTermSize = computed<{ cols: number; rows: number } | null>(
  () =>
    (activeSessionId.value && termSizeMap.get(activeSessionId.value)) || null,
)

/** CPU 动态值（与后端 CpuMetricsPayload 对应） */
export interface CpuMetricsData {
  /** 总体使用率 0~100 */
  util: number
  /** 1/5/15 分钟平均负载（运行队列长度，非百分比）；无法采集为 null */
  load: [number, number, number] | null
}

/** 内存与 Swap 动态值（字节，与后端 MemMetrics 对应） */
export interface MemMetricsData {
  total: number
  available: number
  used: number
  /** Swap 总量；为 0 表示主机无 swap，前端隐藏 Swap 区块 */
  swap_total: number
  swap_free: number
  swap_used: number
}

/** 网络动态值（与后端 NetMetricsPayload 对应；速率 bytes/s，计数为累计值） */
export interface NetMetricsData {
  /** 接收速率 bytes/s */
  rx_rate: number
  /** 发送速率 bytes/s */
  tx_rate: number
  /** 累计接收字节 */
  rx_bytes: number
  /** 累计发送字节 */
  tx_bytes: number
}

/** 单个挂载点磁盘用量（字节，与后端 DiskMetrics 对应） */
export interface DiskMetricsData {
  /** 挂载点 */
  mount: string
  /** 文件系统类型（ext4/xfs/overlay/tmpfs…，FinalShell 磁盘表同款列）；df 无 -T 支持时为空串 */
  fs?: string
  /** 总容量 */
  total: number
  /** 已用 */
  used: number
  /** 可用 */
  available: number
  /** 使用率 0~100 */
  pct: number
}

/** 单个 Top 进程（与后端 ProcItemPayload 对应） */
export interface ProcMetricsData {
  pid: number
  /** 进程名 comm（已去括号） */
  name: string
  /** 区间 CPU 占用 %（单核封顶 100，多核可超） */
  cpu: number
  /** 常驻内存字节（RSS） */
  rss: number
  /** 所属 docker 容器名（非容器进程为空；容器识别见后端 cgroup 提取） */
  container: string
}

/** 进程区：全量进程数 + CPU Top 5；`all` 仅进程弹窗订阅期间下发 */
export interface ProcsMetricsData {
  /** 主机当前进程总数 */
  total: number
  top: ProcMetricsData[]
  /** 全量进程（按 CPU 降序）；未订阅时后端不下发该字段 */
  all?: ProcMetricsData[]
}

/** 单个服务的磁盘读写速率（与后端 IoServicePayload 对应） */
export interface IoServiceData {
  /** 服务名：systemd 单元名（含 .service）或容器名（查不到名称时 12 位短 ID） */
  name: string
  /** `svc` = systemd 单元；`ctr` = 容器 scope */
  kind: 'svc' | 'ctr'
  /** 读速率 bytes/s */
  read: number
  /** 写速率 bytes/s */
  write: number
}

/** 磁盘 IO 区块：整机速率 + 按服务速率榜（0x06 io 字段，仅页签可见时下发） */
export interface IoMetricsData {
  /** 整机读速率 bytes/s（只累加整块物理盘，不含分区/loop/dm） */
  read_rate: number
  /** 整机写速率 bytes/s */
  write_rate: number
  /** 服务榜（后端按合计降序截断到 12 条）；全量模式下为空 */
  services: IoServiceData[]
  /** 全量服务列表；仅磁盘 IO 弹窗订阅期间下发 */
  all?: IoServiceData[]
  /** 主机能否按服务统计（需 cgroup v2 + 能读到 io.stat）；false 时只显示整机速率 */
  services_supported: boolean
  /** 不能按服务统计的具体原因（cgroup v1 / 无 systemd 层级 / io 控制器未启用） */
  unsupported_reason?: string
  /**
   * 服务级数据来源：`v2` = cgroup v2 io.stat；`v1` = cgroup v1 blkio；
   * `proc` = 进程级兜底（v1 且 blkio 不可读时，只能覆盖当前用户可见的进程）
   */
  services_source?: string
}

/** 主机动态指标（0x06 帧；cpu.util/load + mem/swap + net + disks + procs + gpus + io） */
export interface MetricsData {
  /** 后端采集序号，从 1 递增 */
  seq: number
  cpu: CpuMetricsData
  mem: MemMetricsData
  net: NetMetricsData
  /** 可切换的网卡名（非 lo）；不足两个时监控页签不显示切换入口 */
  net_ifaces?: string[]
  /** 真实挂载点磁盘用量（后端低频夹带，非夹带轮沿用上一次结果） */
  disks: DiskMetricsData[]
  /** 进程总数与 CPU Top 5 */
  procs: ProcsMetricsData
  /** GPU 卡列表（无 GPU 主机为空数组，侧栏区块隐藏） */
  gpus: GpuMetricsData[]
  /** 磁盘读写速率；仅在磁盘 IO 页签订阅期间存在，退订后字段消失 */
  io?: IoMetricsData
  /** 本帧是否只更新 IO 区块（磁盘 IO 走独立采集通道，单独发一帧）。
   *  true 时前端不推进网络 sparkline——否则同一个采样点会被记两次。 */
  io_only?: boolean
}

/** 每会话最新一帧动态指标。shallowRef：每帧整体替换 value 字段，
 *  Map 按前端会话 id 隔离；关闭会话时清理，断线保留最后一帧 */
const metricsMap = shallowRef(new Map<string, MetricsData>())
/** 每会话 Shell 当前工作目录（由 0x08 帧推送，SFTP 面板据此同步） */
const sftpCwdMap = shallowRef(new Map<string, string>())
export const activeMetrics = computed<MetricsData | null>(
  () => (activeSessionId.value && metricsMap.value.get(activeSessionId.value)) || null,
)
/** 活动会话的 Shell CWD（由 0x08 帧驱动），SFTP 面板 watch 它实现 Shell→SFTP 同步 */
export const activeSftpCwd = computed<string | null>(
  () => (activeSessionId.value && sftpCwdMap.value.get(activeSessionId.value)) || null,
)

/** sparkline 采样点数（与旧右侧栏网络曲线一致） */
const NET_SPARK_LEN = 28
/** 每会话网络速率历史（bytes/s），随 0x06 帧推进；关闭会话时清理，断线冻结在最后画面 */
const netHistMap = shallowRef(new Map<string, { up: number[]; down: number[] }>())
const EMPTY_NET_HIST = {
  up: new Array(NET_SPARK_LEN).fill(0) as number[],
  down: new Array(NET_SPARK_LEN).fill(0) as number[],
}
export const activeNetHist = computed<{ up: number[]; down: number[] }>(() => {
  const id = activeSessionId.value
  return (id && netHistMap.value.get(id)) || EMPTY_NET_HIST
})

/** 切换采样网卡时清空该会话曲线历史：不同网卡的速率不能拼成同一条线 */
export function clearNetHist(id: string) {
  if (!netHistMap.value.has(id)) return
  netHistMap.value.delete(id)
  triggerRef(netHistMap)
}

const textEncoder = new TextEncoder()
const textDecoder = new TextDecoder()

/* ============================================================
 * MOTD 前端渲染：后端只下发结构化指令 [{t,text,cls}]，
 * 配色逐值取自当前终端配色方案（与 xterm 主题同一份定义，见 lib/termThemes.ts）。
 * 反引号 `...` 段切换链接高亮色，反引号本身不显示。
 * ============================================================ */
interface TermCmd {
  t: string
  text?: string
  cls?: string
}
/** cls → ANSI SGR 前景参数（truecolor）。MOTD 在连接时一次性写入终端，
 *  切换配色后已写入的不重绘，新连接即用新配色。未知 cls 落正文弱档（dim）。 */
function motdSgr(cls: string, p: TermPalette): string {
  switch (cls) {
    case 'brand': return hexToSgr(p.brand)
    case 'green': return hexToSgr(p.ansi.green)
    case 'warn': return hexToSgr(p.ansi.yellow)
    case 'err': return hexToSgr(p.ansi.red)
    case 'cmd':
    case 'white': return hexToSgr(p.foreground)
    default: return hexToSgr(p.dim)
  }
}

/** 把 Motd 帧 payload 渲染为带 ANSI 配色的终端字节（首尾各留一空行） */
function renderMotd(payload: Uint8Array): Uint8Array {
  let cmds: TermCmd[]
  try {
    cmds = JSON.parse(textDecoder.decode(payload)) as TermCmd[]
  } catch {
    return new Uint8Array(0)
  }
  if (!Array.isArray(cmds)) return new Uint8Array(0)

  const p = termPalette.value
  const sgrLink = hexToSgr(p.link)

  let out = '\r\n'
  for (const cmd of cmds) {
    if (cmd.t !== 'print') continue
    const sgr = motdSgr(cmd.cls ?? '', p)
    out += `\x1b[${sgr}m`
    const segs = (cmd.text ?? '').split('`')
    segs.forEach((seg, i) => {
      if (i % 2 === 1) {
        out += `\x1b[${sgrLink}m${seg}\x1b[${sgr}m`
      } else {
        out += seg
      }
    })
    out += '\x1b[0m\r\n'
  }
  out += '\r\n'
  return textEncoder.encode(out)
}

/** 终端写入回调：TerminalPane 为每个会话注册，数据最终进 xterm.write */
type TermSink = (data: Uint8Array) => void
const termSinks = new Map<string, TermSink>()
/** sink 注册前到达的帧先排队，注册后补发（避免丢掉连接初期的欢迎输出） */
const pendingFrames = new Map<string, Uint8Array[]>()
/** 每个会话的 PTY 尺寸（重连时复用） */
const termSizes = new Map<string, { cols: number; rows: number }>()
/** 同上的响应式副本：供状态栏实时显示当前终端列×行（xterm fit 即更新） */
const termSizeMap = reactive(new Map<string, { cols: number; rows: number }>())

function deliver(id: string, payload: Uint8Array) {
  const sink = termSinks.get(id)
  if (sink) {
    sink(payload)
    return
  }
  const q = pendingFrames.get(id) ?? []
  q.push(payload)
  pendingFrames.set(id, q)
}

/** Tauri Channel 收到的 Vec<u8> 可能表现为 number[] / ArrayBuffer / Uint8Array，统一转换 */
function toU8(raw: unknown): Uint8Array {
  if (raw instanceof Uint8Array) return raw
  if (raw instanceof ArrayBuffer) return new Uint8Array(raw)
  return new Uint8Array(raw as number[])
}

/** 解析一帧并分发：DATA → xterm；EXIT/ERROR → 状态流转 + 终端提示 */
function handleFrame(id: string, frame: Uint8Array) {
  if (frame.length < 5) return
  const type = frame[0]!
  const len = ((frame[1]! << 24) | (frame[2]! << 16) | (frame[3]! << 8) | frame[4]!) >>> 0
  const payload = frame.subarray(5, Math.min(5 + len, frame.length))

  if (type === FRAME_DATA) {
    deliver(id, payload)
    return
  }
  // 远程桌面帧：画面更新 / 会话信息 / 远端剪贴板
  if (type === FRAME_DESKTOP) {
    applyDesktopFrame(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_INFO) {
    applyDesktopInfo(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_CLIPBOARD) {
    applyDesktopClipboard(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_CLIPBOARDFILES) {
    applyDesktopClipboardFiles(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_RTT) {
    applyDesktopRtt(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_POINTER) {
    applyDesktopPointer(id, payload)
    return
  }
  if (type === FRAME_DESKTOP_TRACE) {
    // 连接过程轨迹：分段握手的耗时（连接卡片）
    applyDesktopTrace(id, payload)
    return
  }
  if (type === FRAME_MOTD) {
    // MOTD 首帧：本地渲染后写入终端（此时 PTY 数据尚未到达，严格先于 PS1）
    const bytes = renderMotd(payload)
    if (bytes.length) deliver(id, bytes)
    return
  }
  if (type === FRAME_HOST_INFO) {
    // 主机静态信息：存入按会话隔离的 map，供左栏监控面板读取
    try {
      const info = JSON.parse(textDecoder.decode(payload)) as HostInfoData
      hostInfoMap.set(id, info)
      // 探测到的 PRETTY_NAME 比新建主机时的占位串准确，回写主机列表
      // （外部连接不落盘；N/A 表示远端无 /etc/os-release，保留占位）
      const s = sessions.value.find(x => x.id === id)
      const distro = info.distro?.trim()
      if (s && !s.host.external && distro && distro !== 'N/A') setHostOs(s.host.id, distro)
    } catch {
      // 单帧解析失败不影响终端主流程
    }
    return
  }
  if (type === FRAME_ALGO) {
    // 协商算法：状态栏显示真实主机密钥/加密/终端类型/编码
    try {
      const a = JSON.parse(textDecoder.decode(payload)) as AlgoInfoData
      algoMap.set(id, a)
    } catch {
      // 单帧解析失败不影响终端主流程
    }
    return
  }
  if (type === FRAME_METRICS) {
    // 动态指标：按会话隔离存入最新一帧（CPU/内存/网络/...）
    try {
      const m = JSON.parse(textDecoder.decode(payload)) as MetricsData
      metricsMap.value.set(id, m)
      triggerRef(metricsMap)
      // 同步推进该会话的网络速率 sparkline（bytes/s；旧后端无 net 字段时跳过）
      // io_only 帧只更新磁盘 IO 区块，不推进 sparkline（同一采样点不能记两次）
      if (m.net && !m.io_only) {
        let hist = netHistMap.value.get(id)
        if (!hist) {
          hist = {
            up: new Array(NET_SPARK_LEN).fill(0),
            down: new Array(NET_SPARK_LEN).fill(0),
          }
          netHistMap.value.set(id, hist)
        }
        hist.up.push(m.net.tx_rate)
        hist.up.shift()
        hist.down.push(m.net.rx_rate)
        hist.down.shift()
        triggerRef(netHistMap)
      }
    } catch {
      // 单帧解析失败不影响终端主流程
    }
    return
  }
  if (type === FRAME_RTT) {
    // 链路 RTT：直写 host.lat 运行时字段。不走 updateHost——lat 不入持久化，
    // 避免 30s 周期触发一次 save_connection 写盘；s.host 是 hosts 数组项引用，
    // 改属性即响应式生效（状态栏/监控面板消费同一字段）
    try {
      const { ms } = JSON.parse(textDecoder.decode(payload)) as { ms: number }
      const s = sessions.value.find(x => x.id === id)
      if (s && typeof ms === 'number') s.host.lat = Math.round(ms)
    } catch {
      // 单帧解析失败不影响终端主流程
    }
    return
  }
  if (type === FRAME_CWD) {
    // Shell CWD 变更：存入按会话隔离的 map，SFTP 面板 watch activeSftpCwd 后同步目录
    const path = textDecoder.decode(payload)
    if (path) {
      sftpCwdMap.value.set(id, path)
      triggerRef(sftpCwdMap)
    }
    return
  }
  if (type === FRAME_TUNNEL) {
    // 端口转发状态快照：tunnels store 内先校正期望集再整帧替换
    handleTunnelFrame(id, payload)
    return
  }
  if (type === FRAME_EXIT) {
    const s = sessions.value.find(x => x.id === id)
    // 断线即销毁后端会话：触发 cancel 令牌，隧道监听任务退出释放本地端口、
    // 后台任务收尾。不销毁则旧监听永久占用端口（重连后 startTunnel 一直报
    // 端口被占用，只能重启应用）。重复断开幂等（后端 remove 不存在视为成功）。
    const deadId = s?.backendId
    if (deadId && isTauri) {
      // 远程桌面会话走自己的断开命令（SSH 会话表里没有它）
      if (s && isDesktopSession(s)) {
        void invoke('desktop_disconnect', { backendId: deadId }).catch(() => {})
        backendIds.delete(id)
        clearDesktop(id)
      } else {
        void invoke('disconnect_session', { sessionId: deadId }).catch(() => {})
      }
    }
    forgetSudo(deadId)
    if (s) s.backendId = undefined
    // 重连途中旧会话的 EXIT：静默收尾，不写关闭提示、不覆盖 reconnecting 状态
    if (s?.state === 'reconnecting') return
    // 用户手动断开后在途残留的 EXIT：忽略，避免重复提示与误触发自动重连
    if (manualClosed.has(id)) return
    const { reason, lost } = parseExit(payload)
    // 不向终端写任何字节：保留断线瞬间的屏幕快照（含 Vim alt buffer 画面），
    // 断线信息只进浮层字段
    if (s) s.retryAt = null
    setSessionState(id, 'offline')
    if (s) {
      // 服务端给了原因就用它（如「被另一个会话挤掉」）；没有再按丢失与否兜底
      s.disconnectReason = reason || (lost ? '连接已中断（远端无响应）' : '远端会话已结束')
    }
    // 断线时清理隧道快照（保留期望集供重连恢复），让用户看到状态变化
    tunnelSnapshots.value.delete(id)
    triggerRef(tunnelSnapshots)
    // 仅连接意外丢失（无远端退出状态）时自动重连；用户主动 exit 不重连。
    // 远程桌面不自动重连：服务端通常只允许一个会话，重连会把另一个会话踢掉，
    // 两个会话互相踢、无限重连
    if (lost && !s?.host.connType?.match(/vnc|rdp/)) scheduleAutoReconnect(id)
    return
  }
  if (type === FRAME_ERROR) {
    const msg = textDecoder.decode(payload)
    setSessionState(id, 'offline')
    const s = sessions.value.find(x => x.id === id)
    // 同 EXIT 分支：销毁后端会话释放隧道监听端口与后台任务，并置空 backendId
    // （原实现未置空，后续 write/resize 会打到死会话）
    const deadId = s?.backendId
    if (deadId && isTauri) {
      void invoke('disconnect_session', { sessionId: deadId }).catch(() => {})
    }
    forgetSudo(deadId)
    if (s) {
      s.backendId = undefined
      s.retryAt = null
      s.disconnectReason = `连接错误：${msg}`
    }
    // 断线时清理隧道快照（保留期望集供重连恢复），让用户看到状态变化
    tunnelSnapshots.value.delete(id)
    triggerRef(tunnelSnapshots)
    if (!manualClosed.has(id)) scheduleAutoReconnect(id)
  }
}

/**
 * 标题栏高度（物理像素）。
 *
 * 远程桌面「铺满窗口」时标题栏**保留**（用户要求留出窗口标题栏），
 * 画面区的高度 = 窗口高度 − 标题栏高度，请求远端分辨率时要把这条扣掉，
 * 否则远端画面比画布高，只能被缩放/裁掉一截（看着就是「格子」和发虚）。
 */
function titleBarPixels(): number {
  const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1
  if (typeof document === 'undefined') return Math.round(42 * dpr)
  // 优先量真实元素（CSS 高度 × dpr = 物理像素）；元素还没挂上就用默认 42px
  const el = document.querySelector<HTMLElement>('header.titlebar.wb')
  const cssH = el && el.offsetHeight > 0 ? el.offsetHeight : 42
  return Math.round(cssH * dpr)
}

/**
 * 当前窗口客户区的物理像素尺寸（画面区大小）。
 *
 * 用来按「窗口实际大小」向服务端请求远端桌面：1:1 时画面不缩放、不发虚，
 * 服务端也省掉一次缩放（更新频率会明显更跟手）。
 * 取不到就退回浏览器视口尺寸，最后兜底 1280×800。
 */
async function currentWindowPixels(): Promise<{ width: number; height: number }> {
  const fallback = { width: 1280, height: 800 }
  // 标题栏常驻，高度要从画面区里扣掉
  const chrome = titleBarPixels()
  if (!isTauri || typeof window === 'undefined') {
    const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1
    return {
      width: Math.round((window?.innerWidth || fallback.width) * dpr),
      height: Math.max(320, Math.round((window?.innerHeight || fallback.height) * dpr) - chrome),
    }
  }
  try {
    const { getCurrentWindow } = await import('@tauri-apps/api/window')
    const size = await getCurrentWindow().innerSize()
    if (size.width > 0 && size.height > 0) {
      return { width: size.width, height: Math.max(320, size.height - chrome) }
    }
  } catch {
    // 拿不到就退回浏览器视口
  }
  const dpr = window.devicePixelRatio || 1
  return {
    width: Math.round(window.innerWidth * dpr),
    height: Math.max(320, Math.round(window.innerHeight * dpr) - chrome),
  }
}

/**
 * 请求远端桌面用的尺寸（物理像素）
 *
 * 优先用**画面区**（.dt-stage）的物理像素：远端分辨率 == 画面区物理像素时，
 * 客户端就是 1:1 直贴（一个远端像素占一个物理像素，不缩放，既最清晰也最快）。
 *
 * 拿不到画面区（工作台还没挂载、面板隐藏着）再退回窗口客户区——这时远端
 * 会比画面区大一圈，连接过程检测的「远端桌面尺寸」之后由跟随请求改回来。
 */
async function desiredDesktopPixels(): Promise<{ width: number; height: number }> {
  const stage = desktopStagePixels.value
  if (stage && stage.width > 0 && stage.height > 0) return stage
  return currentWindowPixels()
}

/** 解析登录密码：优先从系统钥匙串读取，缺失时弹专用密码框询问，
 *  用户输入后回写钥匙串（下次免询问）。Tauri 下 window.prompt 不可用。 */
async function resolvePassword(host: Host): Promise<string> {
  // 本次会话内已缓存的密码直接用（避免重连反复查钥匙串）
  if (host.password) return host.password

  // 外部连接：密码只来自 ssh:// 链接、只留在内存——既不读也不写系统钥匙串；
  // 链接未内嵌密码时仍弹框询问一次（堡垒机一般不需要走到这里）
  if (host.external) {
    const pw = await promptPassword(`输入 ${host.user}@${host.ip} 的登录密码：`)
    if (pw) host.password = pw
    return pw ?? ''
  }

  // Tauri 环境：尝试从系统钥匙串读取
  if (isTauri) {
    try {
      const stored = await invoke<string | null>('get_connection_password', { id: host.id })
      if (stored) {
        host.password = stored
        return stored
      }
    } catch (e) {
      console.warn('get_connection_password 失败，回退到弹框询问:', e)
    }
  }

  // 钥匙串无密码 → 弹框询问
  const pw = await promptPassword(`输入 ${host.user}@${host.ip} 的登录密码：`)
  if (pw != null && pw !== '') {
    host.password = pw
    // 回写钥匙串，下次连接免询问
    if (isTauri) {
      invoke('save_connection_password', { id: host.id, password: pw }).catch(e =>
        console.error('save_connection_password 失败:', e),
      )
    }
  }
  return pw ?? ''
}

/**
 * 彩色提示符初始化（完全符合透传架构，前端零参与）。
 *
 * 后端经独立 exec 通道把脚本静默写入远端 /tmp 唯一临时文件，PTY 开启后
 * 立即经写队列注入 source 命令（tty 缓冲暂存，shell 就绪即执行）；
 * 初始化期间的 PTY 输出被后端 hold 住，直到脚本末尾输出不可见 OSC marker
 * 才放行——注入命令的回显行由后端按内容从这段缓冲里剥掉（不发清行序列，
 * 那会连服务器自己的 profile 告警一起抹掉），着色 PS1 与 marker 同帧到达 xterm，
 * 用户看到的第一个画面就是最终态，无任何闪烁/切换。
 * /tmp 不可写或 3s 未见 marker 时后端自动降级为直通。
 *
 * - 提示符仍完全由远端 shell 的 PS1/PROMPT 生成，Rhost 不构造、不拼接、不解析输出流；
 * - 远端已有彩色提示符（oh-my-zsh、p10k 等）时脚本自动跳过，不覆盖用户配置；
 * - 行首空格配合常见 HISTCONTROL=ignorespace 配置使其不进 bash 历史；
 * - fish 非 POSIX 语法不兼容（会显示一行错误），可在全局设置关闭彩色提示符。
 */
interface ConnectResult {
  sessionId: string
}

/** connect_ssh 载荷里的跳板链一项 */
interface JumpSpecPayload {
  host: string
  port: number
  username: string
  password?: string
  keyPath?: string
  passphrase?: string
  trustHostKey: boolean
  trustFingerprint?: string
  trustHostKeyPersist: boolean
  viaShell: boolean
  relayPrelude: string
  relayCommand: string
}

/**
 * 跳板链的会话级缓存：按跳序号（从 1 起）存这一跳的口令与主机密钥确认结果。
 *
 * 一次连接里链的顺序是固定的（第 1 跳永远是离目标最近的那台），
 * 所以按序号索引比按地址更稳——同一台机器可能出现在链的不同位置。
 */
const jumpPassphrases = new Map<number, string>()
const jumpTrusts = new Map<number, { fp: string; persist: boolean }>()

/** 取跳板机的登录密码：钥匙串优先，没有则弹框询问并回写钥匙串 */
async function resolveJumpPassword(hop: JumpChainHop): Promise<string> {
  if (isTauri) {
    try {
      const stored = await invoke<string | null>('get_connection_password', { id: hop.hostId })
      if (stored) return stored
    } catch (e) {
      console.warn('读取跳板机密码失败，回退到弹框询问:', e)
    }
  }
  const pw = await promptPassword(`输入跳板机 ${hop.username}@${hop.host} 的登录密码：`)
  if (pw != null && pw !== '' && isTauri) {
    invoke('save_connection_password', { id: hop.hostId, password: pw }).catch(e =>
      console.error('save_connection_password 失败:', e),
    )
  }
  return pw ?? ''
}

/** 把后端解析出的跳板链转成 connect_ssh 载荷（凭据在此处收集） */
async function buildJumpChain(hops: JumpChainHop[]): Promise<JumpSpecPayload[]> {
  const out: JumpSpecPayload[] = []
  for (let i = 0; i < hops.length; i++) {
    const hop = hops[i]!
    const keyPath = hop.keyPath || undefined
    const trust = jumpTrusts.get(i + 1)
    out.push({
      host: hop.host,
      port: hop.port,
      username: hop.username,
      // 公钥认证时密码不参与；私钥加密的口令按跳序号缓存
      password: keyPath ? undefined : await resolveJumpPassword(hop),
      keyPath,
      passphrase: keyPath ? jumpPassphrases.get(i + 1) : undefined,
      trustHostKey: !!trust,
      trustFingerprint: trust?.fp,
      trustHostKeyPersist: trust?.persist ?? true,
      viaShell: hop.viaShell,
      relayPrelude: hop.relayPrelude,
      relayCommand: hop.relayCommand,
    })
  }
  return out
}

/**
 * 建立后端 SSH 连接：创建独立 Channel，invoke connect_ssh，帧流进 xterm。
 *
 * 主机密钥 TOFU 两阶段确认（hostkey-verification-design.md §6.6）：
 * 首连后端返回 HOSTKEY_UNKNOWN/HOSTKEY_MISMATCH 前缀错误 → 弹窗确认 →
 * 以 trustHostKey=true + 用户确认的指纹重试一次（trustFp 只在本重试传）；
 * 「仅本次连接」不写 known_hosts（trustPersist=false），下次连接重新确认。
 *
 * 跳板链：每一跳独立认证、独立校验主机密钥。跳板机的主机密钥确认与
 * 私钥口令都按跳序号缓存（jumpTrusts / jumpPassphrases），
 * 确认后带着该跳的凭据重试整条链。
 */
async function connectBackend(
  s: Session,
  cols: number,
  rows: number,
  trustHostKey = false,
  trustFp?: string,
  trustPersist = true,
) {
  // 远程桌面（VNC / RDP）走另一条通路：命令与帧类型都不同
  if (isDesktopSession(s)) {
    await connectDesktopBackend(s)
    return
  }
  if (!isTauri) {
    deliver(s.id, textEncoder.encode('\x1b[33m[dev] 浏览器模式无 Tauri 后端，无法建立 SSH 连接\x1b[0m\r\n'))
    setSessionState(s.id, 'offline')
    return
  }
  // 首次连接与重连（自动/手动）共用本函数：端口转发恢复策略按入口状态分流
  const wasReconnecting = s.state === 'reconnecting'
  setSessionState(s.id, s.state === 'reconnecting' ? 'reconnecting' : 'connecting')
  // 连接代次 +1：本次 invoke 在途期间若用户断开/再次重连，代次会失配
  const gen = (connectGen.get(s.id) ?? 0) + 1
  connectGen.set(s.id, gen)

  // 每会话独立 Channel：二进制帧直推，不经过 Emitter/JSON。
  // 代次门：旧连接的 Channel 不会被自动关闭，快速连续重连/取消后旧通道帧
  // 仍可能到达——非当前代次一律丢弃，防止两条 PTY 流混写同一终端、
  // 或孤儿输出污染断线快照
  const channel = new Channel<number[] | ArrayBuffer | Uint8Array>()
  channel.onmessage = raw => {
    if (gen !== connectGen.get(s.id)) return
    handleFrame(s.id, toU8(raw))
  }

  // 跳板链：先解析链（后端负责成环/断链判断），再收集每一跳的凭据
  // hops 在 catch 分支也要用（跳板的主机密钥/私钥口令要按跳序号提示用户）
  let hops: JumpChainHop[] = []
  let jumpChain: JumpSpecPayload[] = []
  try {
    try {
      hops = await resolveJumpChain(s.host.id)
      jumpChain = await buildJumpChain(hops)
    } catch (e) {
      const msg = String(e)
      if (msg.startsWith('JUMP_CHAIN_INVALID')) {
        s.disconnectReason = '跳板路由已失效，请先修复路由'
        s.retryAt = null
        setSessionState(s.id, 'offline')
        toast('跳板路由已失效，请先修复路由', 'err', 3600)
        return
      }
      throw e
    }
    // 密钥认证：keyPath 存在时跳过密码询问，凭据由一键连接门禁阶段收集并暂存在 host 上
    const keyPath = s.host.keyPath
    // 外部连接（堡垒机链接）：只保留业务真正需要的那一条通道——MOTD、彩色提示符、
    // init 脚本环境变量全部关闭（它们各自要开一条 exec 子通道并写远端 /tmp）
    const external = s.host.external
    const res = await invoke<ConnectResult>('connect_ssh', {
      payload: {
        host: s.host.ip,
        port: s.host.port,
        username: s.host.user,
        password: keyPath ? undefined : await resolvePassword(s.host),
        keyPath,
        passphrase: keyPath ? s.host.keyPassphrase : undefined,
        cols,
        rows,
        // 连接成功后由后端采集服务器状态并绘制 MOTD 状态面板；
        // 开启时后端同时走 exec 路径抑制 sshd 原生 MOTD/Last login
        motd: external ? false : savedSettings.motd,
        // 自定义 MOTD ASCII LOGO：开关关闭（或文本为空）传空串，面板不绘制 LOGO 段
        motdLogo: external || !savedSettings.motdLogoOn ? '' : savedSettings.motdLogo,
        // 彩色提示符：后端在 PTY 开启后自动注入并 hold 初始化输出至脚本完成，
        // 前端首帧即着色 PS1 的最终画面，无需任何时序编排
        colorPrompt: external ? false : savedSettings.colorPrompt,
        // 环境变量：随 init 脚本 export 注入远端 shell（绕过 sshd AcceptEnv 限制）
        env: external ? [] : savedSettings.env.map(e => [e.key, e.value]),
        // 传输层保活间隔（秒）：0 = 禁用，未配置走缺省 30s
        keepaliveSecs: s.host.keepalive ?? 30,
        // 连接建立总超时（秒，TCP 建连 + 握手 + 认证）：0 = 不限制，未配置走缺省 30s
        connectTimeoutSecs: s.host.connectTimeout ?? 30,
        // 主机密钥 TOFU 二阶段：重试时带用户确认的指纹（后端校验格式并比对本次握手）；
        // 仅本次连接 trustPersist=false，后端跳过 known_hosts 落盘
        trustHostKey,
        trustFingerprint: trustFp,
        trustHostKeyPersist: trustPersist,
        // 外部连接单通道 / 仅 SFTP（不申请 PTY），后端在开通道那一层落实取舍
        singleChannel: !!external,
        sftpOnly: external === 'sftp',
        // 跳板链（按连接顺序：最外层在前）：空 = 直连目标
        jumpChain,
      },
      channel,
    })
    // 代次失配：等待期间用户已断开或发起了更新的连接，本次结果作废。
    // 后端会话已建立但前端不再需要——主动断开这个孤儿，避免后台泄漏连接
    if (gen !== connectGen.get(s.id)) {
      void invoke('disconnect_session', { sessionId: res.sessionId }).catch(() => {})
      return
    }
    s.backendId = res.sessionId
    // 建连成功：清除自动重连计数与手动断开标记（首次连接时本就为空，幂等）
    reconnectAttemptMap.delete(s.id)
    manualClosed.delete(s.id)
    // 全新 PTY：丢弃旧连接残帧、清断线信息，并通知 TerminalPane reset 终端——
    // 断线前的屏幕快照（含 Vim alt buffer）在此刻才被清掉，进入干净 shell 提示符
    pendingFrames.delete(s.id)
    s.disconnectReason = ''
    s.retryAt = null
    s.resetSeq++
    setSessionState(s.id, 'online')
    // 记录历史会话（首页右栏展示，用于快速重连）
    addRecentConnection(s)
    // 端口转发：首连按 tunnelAutoStart 批量启动 enabled 规则；重连按期望集恢复
    //（内部各自清理旧快照/期望集；失败只 toast，不回滚连接状态、不写终端缓冲）
    if (wasReconnecting) void restoreOnReconnect(s)
    else void startSavedOnConnect(s)
  } catch (e) {
    // 代次失配：失败已无关当前状态（用户已断开或更新的连接在进行），静默丢弃
    if (gen !== connectGen.get(s.id)) return
    const msg = String(e)
    // ---- 跳板链上某一跳的私钥加密：弹口令框后带着该跳的口令重试整条链 ----
    const km = /^KEY_ENCRYPTED:\s*第\s*(\d+)\s*跳/.exec(msg)
    if (km) {
      const index = Number(km[1])
      const hop = hops[index - 1]
      const pw = await promptPassword(
        `跳板机 ${hop?.host ?? ''} 的私钥已加密，输入口令解锁：`,
        '输入私钥口令',
        '输入私钥口令（passphrase）',
      )
      if (pw == null) {
        s.disconnectReason = '连接失败：未输入私钥口令'
        s.retryAt = null
        setSessionState(s.id, 'offline')
        return
      }
      jumpPassphrases.set(index, pw)
      await connectBackend(s, cols, rows, trustHostKey, trustFp, trustPersist)
      return
    }
    // ---- 主机密钥校验失败分流（HOSTKEY_UNKNOWN / HOSTKEY_MISMATCH，§6.6）----
    const hk = parseHostKeyError(msg)
    if (hk) {
      const wasAutoReconnecting = reconnectAttemptMap.has(s.id)
      // 终止自动重连循环：该分流先于 scheduleAutoReconnect 续试判断直接返回
      clearReconnectTimer(s.id)
      reconnectAttemptMap.delete(s.id)
      // 错误信息只进浮层字段（状态点置 offline 即错误红 st-err，悬停可见全文），
      // 不写入终端缓冲（保留断线前画面）
      s.disconnectReason = `主机密钥校验失败：${hk.algo}|${hk.fingerprint}`
      s.retryAt = null
      setSessionState(s.id, 'offline')
      if (wasAutoReconnecting) {
        // 自动重连中：不弹窗（后台循环重试禁止打断用户），但不得只把信息藏在
        // disconnectReason（否则服务器密钥变更表现为「反复掉线且无解释」）——
        // 显性告知一次性 toast（本分流直接返回、循环已终止，天然只发一次）
        toast('主机密钥校验失败，请手动重新连接完成指纹确认', 'err', 4000)
        return
      }
      // 手动路径（首连/手动重连）：弹窗确认后带 trust 重试一次；取消维持失败态。
      // save/update → 落盘；once → 仅本次连接（不落盘）
      // 跳板链上的某一跳：确认结果按跳序号缓存，重试时只带该跳的 trust
      const hop = hk.jump ? hops[hk.jump - 1] : undefined
      const action = await confirmHostKey({
        kind: hk.kind,
        host: hk.hopHost ?? hop?.host ?? s.host.ip,
        port: hop?.port ?? s.host.port,
        algo: hk.algo,
        fingerprint: hk.fingerprint,
        pubkey: hk.pubkey,
      })
      if (action !== 'reject') {
        if (hk.jump) {
          jumpTrusts.set(hk.jump, { fp: hk.fingerprint, persist: action !== 'once' })
          await connectBackend(s, cols, rows, trustHostKey, trustFp, trustPersist)
        } else {
          await connectBackend(s, cols, rows, true, hk.fingerprint, action !== 'once')
        }
      }
      return
    }
    // 错误信息只进浮层字段，不写入终端缓冲（保留断线前画面）
    s.disconnectReason = `连接失败：${msg}`
    s.retryAt = null
    setSessionState(s.id, 'offline')
    // 处于自动重连流程中（attemptMap 有记录）：失败后按退避策略续试；
    // 初次连接/手动重连失败不自动续试，等待用户操作
    if (reconnectAttemptMap.has(s.id)) scheduleAutoReconnect(s.id)
  }
}

/**
 * 桌面连接用的已存密码：只看内存缓存与系统钥匙串，**不弹框**。
 *
 * 没带密码就照常去连——服务端真要求密码时，连接会以 `AUTH_REQUIRED:` /
 * `AUTH_FAILED:` 失败，再由 connectDesktopBackend 弹框询问并重试；这样不需要
 * 密码的 VNC 服务器不会被一上来就弹框打扰。外部连接不读钥匙串（与
 * resolvePassword 一致）。
 */
async function storedDesktopPassword(host: Host): Promise<string> {
  if (host.password) return host.password
  if (host.external) return ''
  if (isTauri) {
    try {
      const stored = await invoke<string | null>('get_connection_password', { id: host.id })
      if (stored) {
        host.password = stored
        return stored
      }
    } catch (e) {
      console.warn('get_connection_password 失败:', e)
    }
  }
  return ''
}

type DesktopAuthKind = 'required' | 'credentials' | 'failed'

/**
 * 把桌面连接失败信息归类成认证类错误。
 *
 * 后端（vnc.rs / rdp.rs）在认证类错误前加了机器可读前缀：
 * - `AUTH_REQUIRED:` 服务器要密码但这次没带（或密码为空）；
 * - `AUTH_CREDENTIALS_REQUIRED:` 服务器要「用户名+密码」账号认证（如 Apple 远程
 *   桌面 / macOS 屏幕共享），而这次没填用户名；
 * - `AUTH_FAILED:` 带了凭据但被服务端拒绝（密码或账号不对）。
 *
 * `passwordUsed` 为空时把「带了凭据被拒」降级为「需要密码」：RDP 用空密码去连
 * 同样表现为登录失败，这时应该先问用户要密码，而不是直接报认证失败。
 */
function classifyDesktopAuthError(
  raw: string,
  passwordUsed: string,
): { kind: DesktopAuthKind; text: string } | null {
  const msg = String(raw ?? '')
  const m = /AUTH_(CREDENTIALS_REQUIRED|REQUIRED|FAILED):\s*([\s\S]*)$/.exec(msg)
  if (!m) return null
  let kind: DesktopAuthKind =
    m[1] === 'CREDENTIALS_REQUIRED' ? 'credentials' : m[1] === 'REQUIRED' ? 'required' : 'failed'
  if (kind === 'failed' && !passwordUsed) kind = 'required'
  return { kind, text: (m[2] || '').trim() }
}

/**
 * 远程桌面连接：命令 connect_desktop，帧走 0x0B/0x0C/0x0D。
 *
 * 传输方式：目标主机若配了跳板路由则经跳板（viaJump），否则直连（direct）。
 * 凭据沿用钥匙串/弹框那一条路（与 SSH 密码同源）：先拿已存密码（不弹框）去连；
 * 服务端要求密码/账号而没带、或带了被拒时，弹框收集后重试（最多 3 次尝试），
 * 新凭据写回主机与钥匙串。
 */
async function connectDesktopBackend(s: Session) {
  if (!isTauri) {
    setSessionState(s.id, 'offline')
    return
  }
  // 同一会话只允许一条在途连接：面板挂载与列表监听可能各触发一次，
  // 并发连接会让服务端把先建的那条踢掉（「另一个用户已连接」）
  if (desktopConnecting.has(s.id)) return
  desktopConnecting.add(s.id)
  const gen = (connectGen.get(s.id) ?? 0) + 1
  connectGen.set(s.id, gen)
  setSessionState(s.id, 'connecting')
  // 上一次的连接轨迹（多半是失败的面板）作废：这次从头数
  connectTraces.delete(s.id)

  // 每次尝试用独立 Channel：失败那一轮迟到的轨迹/帧不会混进重试成功的会话
  const makeChannel = () => {
    const ch = new Channel<number[] | ArrayBuffer | Uint8Array>()
    ch.onmessage = raw => {
      if (gen !== connectGen.get(s.id)) return
      handleFrame(s.id, toU8(raw))
    }
    return ch
  }
  let lastPassword = ''

  try {
    // 跳板链：有路由则经跳板连接桌面（凭据随每一跳收集）
    let jumpChain: JumpSpecPayload[] = []
    try {
      const hops = await resolveJumpChain(s.host.id)
      jumpChain = await buildJumpChain(hops)
    } catch (e) {
      const msg = String(e)
      if (msg.startsWith('JUMP_CHAIN_INVALID')) {
        s.disconnectReason = '跳板路由已失效，请先修复路由'
        s.retryAt = null
        setSessionState(s.id, 'offline')
        toast('跳板路由已失效，请先修复路由', 'err', 3600)
        return
      }
      throw e
    }

    let password = await storedDesktopPassword(s.host)
    lastPassword = password
    // RDP 画质与缩放：远端缩放「匹配显示器」时传本机显示缩放（Retina 为 200）。
    // 这是远端会话的 DPI 缩放（desktopScaleFactor），服务端据此决定远端界面
    // 的大小；设备物理像素密度是另一个字段，协议栈只收 100/140/180，传 200
    // 会让整条连接直接失败。
    const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1
    // 远端缩放：'match' 跟本机显示器，其余是 DPI 档位（100~500）
    const scalePercent =
      s.host.rdpScale === 'match'
        ? Math.round(dpr * 100)
        : Math.min(500, Math.max(100, parseInt(s.host.rdpScale ?? '100', 10) || 100))
    // 主机上定了固定分辨率（工具条「分辨率」菜单）就用它
    const fixed = s.host.rdpWidth && s.host.rdpHeight
      ? { width: s.host.rdpWidth, height: s.host.rdpHeight }
      : null
    // 远端桌面尺寸：主机定了固定分辨率就用它，否则按画面区的物理像素来。
    //
    // 为什么默认跟随画面区（原来的注释说「为了省带宽，默认 1280×800」——实测反了）：
    // - **画面 1:1**：远端分辨率 = 画面区物理像素，客户端不用缩放，
    //   直接贴（实测 0.02ms）；不跟随就要把 1280×800 放大到 1800×982，
    //   GDI 的 HALFTONE 缩放整幅要 28ms，白白多出近一帧的延迟。
    // - **服务端反而更快**：实测（同一台远端、同样动鼠标）：
    //   1280×800 → 10.9 帧/秒、帧间隔中位 35ms；
    //   1808×976 → 12.5 帧/秒、中位 32ms。请求小分辨率时服务端得先把
    //   远端桌面缩下去，缩放本身就是它的开销。
    // - **画面更清晰**：1:1 不用插值，文字不虚。
    //
    // 带宽确实多一点（局域网无压力）；要省带宽就在主机的「分辨率」里定固定尺寸。
    //
    // 注意跟随目标是**画面区**而不是窗口：窗口里还有标题栏、页签栏、工具条
    // 面板，它们都在画面区之外，按窗口请求会让远端比画面区大，只能缩着显示。
    const desktopSize = fixed ?? (await desiredDesktopPixels())

    const isVnc = (s.host.connType || '').toLowerCase() === 'vnc'
    const target = `${s.host.ip}:${s.host.port}`
    type DesktopConnectResult = {
      backendId: string
      protocol: string
      encrypted: boolean
      name: string
    }
    let res: DesktopConnectResult | null = null
    // 最多 3 次尝试：认证失败/缺密码时弹框收集凭据后重试（取消则中止）
    for (let attempt = 0; attempt < 3; attempt++) {
      if (attempt > 0) {
        if (gen !== connectGen.get(s.id)) return
        // 上一次（失败）尝试的轨迹作废，轨迹面板只显示这次成功的过程
        connectTraces.delete(s.id)
      }
      try {
        res = await invoke<DesktopConnectResult>('connect_desktop', {
          payload: {
            protocol: s.host.connType,
            host: s.host.ip,
            port: s.host.port,
            username: s.host.user,
            password,
            transportMode: jumpChain.length ? 'viaJump' : 'direct',
            jumpChain,
            // 画质与带宽选项（对标桌面客户端）
            colorDepth: s.host.rdpColorDepth ?? 32,
            lossyCompression: !!s.host.rdpLossy,
            desktopScaleFactor: scalePercent,
            // 剪贴板共享（CLIPRDR）
            clipboard: !!s.host.rdpClipboard,
            // 远端桌面尺寸（物理像素）：与窗口 1:1，服务端不必缩放
            width: desktopSize.width,
            height: desktopSize.height,
          },
          channel: makeChannel(),
        })
        break
      } catch (e) {
        const raw = String(e)
        const auth = classifyDesktopAuthError(raw, password)
        // 非认证错误、会话已切走、或自动重连流程中（不弹窗打扰）→ 直接上抛
        if (!auth || gen !== connectGen.get(s.id) || reconnectAttemptMap.has(s.id)) throw e
        if (attempt >= 2) throw e

        // 需要用户名+密码：VNC 的 Apple 远程桌面（macOS 屏幕共享）这类；
        // RDP 没填用户名时同理。其余情况只问密码。
        const askUser = auth.kind === 'credentials' || (!isVnc && !s.host.user)
        let note = ''
        let cred: { username: string; password: string } | null = null
        // 空提交不算数：继续弹并提示，直到填了或取消
        while (!cred) {
          const who = `${s.host.user ? s.host.user + '@' : ''}${target}`
          const msg =
            `${auth.text}\n请输入 ${who} 的${askUser ? '用户名与密码' : '密码'}：` +
            (note ? `\n${note}` : '')
          if (askUser) {
            const r = await promptCredentials(
              msg,
              auth.kind === 'failed' ? '认证失败，请重新输入' : '需要用户名与密码',
              s.host.user,
            )
            if (r == null) {
              s.disconnectReason = '连接失败：已取消输入凭据'
              s.retryAt = null
              setSessionState(s.id, 'offline')
              return
            }
            if (!r.username || !r.password) {
              note = '用户名和密码都不能为空，请重新输入。'
              continue
            }
            cred = { username: r.username, password: r.password }
          } else {
            const pw = await promptPassword(
              msg,
              auth.kind === 'failed' ? '认证失败，请重新输入密码' : '需要密码',
              '输入密码',
            )
            if (pw == null) {
              s.disconnectReason = '连接失败：已取消输入密码'
              s.retryAt = null
              setSessionState(s.id, 'offline')
              return
            }
            if (pw === '') {
              note = '密码不能为空，请重新输入。'
              continue
            }
            cred = { username: s.host.user, password: pw }
          }
        }
        if (gen !== connectGen.get(s.id)) return
        password = cred.password
        lastPassword = password
        // 用户名补全/变更：写回会话主机并落盘（外部连接不落盘）
        if (cred.username !== s.host.user) {
          s.host.user = cred.username
          if (!s.host.external) {
            try {
              const updated = await updateHost(
                s.host.id,
                { user: cred.username, connType: s.host.connType },
                s.host.connType ?? 'vnc',
              )
              if (updated) s.host = updated
            } catch (err) {
              console.warn('保存桌面连接用户名失败:', err)
            }
          }
        }
        // 新凭据写回内存与系统钥匙串（下次连接免询问）；外部连接不写钥匙串
        s.host.password = cred.password
        if (!s.host.external) {
          invoke('save_connection_password', { id: s.host.id, password: cred.password }).catch(err =>
            console.error('save_connection_password 失败:', err),
          )
        }
      }
    }
    if (!res) throw new Error('连接未返回结果')
    if (gen !== connectGen.get(s.id)) {
      void invoke('desktop_disconnect', { backendId: res.backendId }).catch(() => {})
      return
    }
    backendIds.set(s.id, res.backendId)
    s.backendId = res.backendId
    reconnectAttemptMap.delete(s.id)
    manualClosed.delete(s.id)
    s.disconnectReason = ''
    s.retryAt = null
    setSessionState(s.id, 'online')
    addRecentConnection(s)
  } catch (e) {
    if (gen !== connectGen.get(s.id)) return
    const msg = String(e)
    // 认证类错误：浮层只显示人话正文（去掉机器前缀）；这类错误不进入自动重连
    // （否则会反复撞同一堵墙），等用户点重连再弹框收集凭据
    const authErr = classifyDesktopAuthError(msg, lastPassword)
    s.disconnectReason = `连接失败：${authErr ? authErr.text : msg}`
    s.retryAt = null
    setSessionState(s.id, 'offline')
    if (!authErr && reconnectAttemptMap.has(s.id)) scheduleAutoReconnect(s.id)
  } finally {
    desktopConnecting.delete(s.id)
  }
}

/**
 * TerminalPane 在 xterm 实例就绪后调用：
 * 注册写入回调、记录 PTY 尺寸，并在会话尚未连接时发起后端连接
 */
export function attachTerminal(id: string, sink: TermSink, cols: number, rows: number) {
  termSinks.set(id, sink)
  termSizes.set(id, { cols, rows })
  termSizeMap.set(id, { cols, rows })
  const pending = pendingFrames.get(id)
  if (pending?.length) {
    pending.forEach(sink)
    pendingFrames.delete(id)
  }
  const s = sessions.value.find(x => x.id === id)
  // sftp:// 外部连接没有 PTY：建连由 openExternalSession 直接发起，这里不再触发，
  // 否则会用一个无意义的 PTY 请求多开一条通道；空白标签（新建窗口）同理，等
  // openSession 双击主机转正后再连
  if (s && !s.backendId && s.state !== 'online' && s.host.external !== 'sftp' && !isBlankSession(s)) {
    void connectBackend(s, cols, rows)
  }
}

/**
 * DesktopPane 在画布就绪后调用：登记渲染 sink，并在会话尚未连接时发起连接
 * （与 attachTerminal 同职责，只是命令与渲染器不同）
 */
export function attachDesktopSession(id: string) {
  const s = sessions.value.find(x => x.id === id)
  if (s && !s.backendId && s.state !== 'online' && !isBlankSession(s)) {
    void connectBackend(s, 80, 24)
  }
}

/** 注销终端数据回调（组件卸载时调用，防止 sink 闭包持有已销毁的 xterm） */
export function detachTerminal(id: string) {
  termSinks.delete(id)
}

/** 前端键盘原始字节写入 PTY（低频控制消息走 invoke/JSON 无妨）。
 *  非 online（断线/重连等待/连接中）一律静默丢弃——输入冻结，
 *  既不下发也不本地回显，终端停留在断线瞬间的静态快照。
 *  返回 invoke Promise：常规调用方无需 await；AI 工具提案写入需判定成败 */
export function sendInput(id: string, data: string | Uint8Array): Promise<void> {
  const s = sessions.value.find(x => x.id === id)
  if (!s?.backendId || !isTauri || s.state !== 'online') return Promise.resolve()
  const bytes = typeof data === 'string' ? textEncoder.encode(data) : data
  // Tauri 序列化 Vec<u8> 需要普通数组（Uint8Array 会被 JSON 序列化成对象）
  return invoke('write_terminal', { sessionId: s.backendId, data: Array.from(bytes) })
}

/* ---- AI 执行结果捕获（M3.1）：开关控制，仅在 aiAutoReturnOutput=true 时启用 ---- */

/** 常见 shell 提示符模式：bash/sh/zsh/fish 的默认与常见自定义 PS1 */
const PROMPT_PATTERNS = [
  /[\$#%>]\s*$/,           // 通用结尾符 + 可选空格
  /\[[^\]]*\][\$#%>]\s*$/, // [user@host ~]$ 风格
  /root@[^:]+:.*#\s*$/,    // root@host:/path#
  /❯\s*$/,                 // starship/oh-my-zsh 常见
]

/** 检测输出是否已回到 shell 提示符（命令执行完毕的近似判定） */
function isPromptLine(text: string): boolean {
  const tail = text.split('\n').pop()?.trim() ?? ''
  return PROMPT_PATTERNS.some(re => re.test(tail))
}

/** AI 提案执行：写入命令并等待输出返回（仅 aiAutoReturnOutput=true 时调用）。
 *  捕获策略：订阅该会话帧，检测提示符出现或超时，截取写入点之后的增量输出。
 *  返回 { output: string, timedOut: boolean } */
export function sendInputAndCapture(
  id: string,
  data: string | Uint8Array,
  timeoutMs = 30000,
): Promise<{ output: string; timedOut: boolean }> {
  const s = sessions.value.find(x => x.id === id)
  if (!s?.backendId || !isTauri || s.state !== 'online') {
    return Promise.resolve({ output: '', timedOut: false })
  }
  const bytes = typeof data === 'string' ? textEncoder.encode(data) : data

  return new Promise((resolve) => {
    const chunks: string[] = []
    let done = false

    // 劫持该会话的 TermSink：先捕获，再透传给 xterm（不干扰正常渲染）
    const origSink = termSinks.get(id)
    termSinks.set(id, (payload: Uint8Array) => {
      if (!done) chunks.push(textDecoder.decode(payload, { stream: true }))
      origSink?.(payload)
    })

    const timer = window.setTimeout(() => finish(true), timeoutMs)
    // 写入命令
    void invoke('write_terminal', { sessionId: s.backendId, data: Array.from(bytes) }).catch(() => finish(false))

    /** 轮询检测提示符（每 300ms；PTY 是流式，无事件通知） */
    const checker = window.setInterval(() => {
      if (done) return
      const text = chunks.join('')
      if (isPromptLine(text)) finish(false)
    }, 300)

    function finish(timedOut: boolean) {
      if (done) return
      done = true
      window.clearTimeout(timer)
      window.clearInterval(checker)
      // 还原 sink（可能已被其他逻辑替换，只还原本 hijack）
      if (origSink) termSinks.set(id, origSink)
      else termSinks.delete(id)
      const raw = chunks.join('')
      // 截断：去头（命令回显）去尾（提示符），保留中间输出
      const lines = raw.split('\r\n')
      const body = lines.slice(1, -1).join('\n').trim()
      resolve({ output: body || raw.trim(), timedOut })
    }
  })
}

/* ============================================================
 * PTY resize：xterm fit → onResize → resize_terminal
 *
 * 时序原则（关键）：
 * 1. leading 立即发送 —— xterm 已同步按新尺寸 reflow，远端必须立刻
 *    收到 window-change 并重绘，否则会出现"新容器 + 旧全屏画面"的错乱；
 * 2. 50ms trailing 合并拖拽期间的高频变化，松手最后一次必达；
 * 3. trailing 期间只要发生过变化（dirty），最终无条件再发一次：
 *    快速"关→开"会让 xterm 多次 reflow，即使最终尺寸 == 初始尺寸，
 *    也要强制远端重绘一次来修复屏幕。
 * ============================================================ */
const RESIZE_TRAIL_MS = 50
/** trailing 定时器（存在即说明处于一次 resize 窗口内） */
const resizeTimers = new Map<string, ReturnType<typeof setTimeout>>()
/** trailing 期间最新待发尺寸 */
const pendingResize = new Map<string, { cols: number; rows: number }>()
/** 上次真正发给后端的尺寸（leading 立即发，保证 xterm 与远端同步） */
const lastSentResize = new Map<string, { cols: number; rows: number }>()

function doResize(id: string, backendId: string, cols: number, rows: number) {
  lastSentResize.set(id, { cols, rows })
  void invoke('resize_terminal', { sessionId: backendId, cols, rows })
}

export function resizeTerminal(id: string, cols: number, rows: number) {
  if (!Number.isInteger(cols) || !Number.isInteger(rows) || cols <= 0 || rows <= 0) return
  // 先更新响应式尺寸：状态栏显示与是否连上后端无关，xterm fit 了就是这个尺寸。
  // termSizes 同步更新——断线期间顶部状态条占位会触发 fit 缩小行数，
  // 重连建连必须按最新尺寸申请 PTY，不能沿用挂载时的旧尺寸
  termSizeMap.set(id, { cols, rows })
  termSizes.set(id, { cols, rows })

  const s = sessions.value.find(x => x.id === id)
  // 后端未连上（backendId 缺失）时无需发送：建连本身就会带上当前尺寸
  if (!s?.backendId || !isTauri) return
  // 与 xterm 当前已发尺寸相同：像素抖动也会触发 fit，但结果没变
  const last = lastSentResize.get(id)
  if (last && last.cols === cols && last.rows === rows && !resizeTimers.has(id)) return

  pendingResize.set(id, { cols, rows })

  // leading：本窗口第一次变化立即发送，远端与 xterm 同步重绘
  if (!resizeTimers.has(id)) {
    doResize(id, s.backendId, cols, rows)
  }

  // trailing：合并后续变化；dirty（有 pending）即最终无条件发送
  const oldTimer = resizeTimers.get(id)
  if (oldTimer) clearTimeout(oldTimer)
  const timer = setTimeout(() => {
    resizeTimers.delete(id)
    const cur = sessions.value.find(x => x.id === id)
    const size = pendingResize.get(id)
    pendingResize.delete(id)
    if (cur?.backendId && size) doResize(id, cur.backendId, size.cols, size.rows)
  }, RESIZE_TRAIL_MS)
  resizeTimers.set(id, timer)
}

/* ============================================================
 * 断线自动重连（指数退避状态机）
 *
 * 单一闸门原则：只有「已建立连接后意外断开」（Exit 帧 lost=true / Error 帧，
 * 或自动重连尝试本身失败）才会调度。用户手动断开、关闭标签、远端主动 exit、
 * 初次连接失败、手动重连失败均不触发。
 *
 * 互斥：每会话最多一个等待定时器（reconnectTimers），重复入口直接忽略；
 * reconnectAttemptMap 的存在同时表示「该会话处于自动重连流程」，
 * connectBackend 失败时据此判断是否续试。
 * ============================================================ */
/** 首次重连等待 1s，逐次翻倍，封顶 30s */
const RECONNECT_BASE_MS = 1000
const RECONNECT_MAX_MS = 30_000

/** 等待中的重连定时器（存在即互斥，拒绝重复调度） */
const reconnectTimers = new Map<string, ReturnType<typeof setTimeout>>()
/** 每会话自动重连尝试次数（响应式，供状态栏/侧栏显示"第 N 次"） */
const reconnectAttemptMap = reactive(new Map<string, number>())
/** 用户手动断开的会话集合：抑制断开指令发出后在途残留的 EXIT 帧重新触发重连 */
const manualClosed = new Set<string>()
/** 连接代次令牌：每次发起/断开连接 +1。在途 invoke 返回后比对代次，
 *  不匹配说明等待期间用户已断开或发起了更新的连接——成功则关掉孤儿后端会话，
 *  失败则不碰状态，防止"已取消的连接延迟返回把状态打回 online"竞态 */
const connectGen = new Map<string, number>()

/** 远程桌面会话的在途连接标记：同一会话不允许并发两条连接 */
const desktopConnecting = new Set<string>()

/** 活动会话当前自动重连尝试次数（0 = 未在自动重连） */
export const activeReconnectAttempt = computed(
  () => (activeSessionId.value && reconnectAttemptMap.get(activeSessionId.value)) || 0,
)

function clearReconnectTimer(id: string) {
  const t = reconnectTimers.get(id)
  if (t) {
    clearTimeout(t)
    reconnectTimers.delete(id)
  }
}

/** 放弃自动重连并清理全部痕迹；markManual 同时登记手动旗标（手动断开场景） */
function cancelAutoReconnect(id: string, markManual = false) {
  clearReconnectTimer(id)
  reconnectAttemptMap.delete(id)
  if (markManual) manualClosed.add(id)
}

/** 指数退避：1s、2s、4s…封顶 30s */
function reconnectDelayMs(attempt: number) {
  return Math.min(RECONNECT_MAX_MS, RECONNECT_BASE_MS * 2 ** (attempt - 1))
}
/** 对外暴露退避时长：重连弹窗的倒计时进度条按该时长做一次收缩动画 */
export function autoReconnectDelayMs(attempt: number) {
  return reconnectDelayMs(attempt)
}

/** 意外断线统一入口：按设置与退避策略调度下一次重连。可安全重复调用（互斥去重） */
function scheduleAutoReconnect(id: string) {
  if (!savedSettings.autoReconnect) return
  if (manualClosed.has(id)) return
  const s = sessions.value.find(x => x.id === id)
  if (!s || s.state === 'online') return
  if (reconnectTimers.has(id)) return // 等待中不重复调度

  const attempt = (reconnectAttemptMap.get(id) ?? 0) + 1
  const max = Math.max(0, Math.round(savedSettings.autoReconnectMaxAttempts) || 0)
  if (max > 0 && attempt > max) {
    reconnectAttemptMap.delete(id)
    // 超限只更新浮层文案，终端快照保持不动
    s.retryAt = null
    s.disconnectReason = `自动重连已停止（连续 ${max} 次失败），可手动重连`
    setSessionState(id, 'offline')
    return
  }

  reconnectAttemptMap.set(id, attempt)
  s.retryAt = Date.now() + reconnectDelayMs(attempt)
  if (!s.disconnectReason) s.disconnectReason = '连接已中断'
  setSessionState(id, 'reconnecting')

  const timer = setTimeout(() => {
    reconnectTimers.delete(id)
    const cur = sessions.value.find(x => x.id === id)
    // 等待期间被用户接管（手动断开/重连/关标签）：放弃本次
    if (!cur || cur.state !== 'reconnecting' || manualClosed.has(id)) return
    // 等待期间用户关闭了自动重连开关：回到已断开态，不再续试
    if (!savedSettings.autoReconnect) {
      reconnectAttemptMap.delete(id)
      cur.retryAt = null
      cur.disconnectReason = '连接已中断（自动重连已关闭）'
      setSessionState(id, 'offline')
      return
    }
    cur.retryAt = null // 尝试进行中，浮层转"正在重连"
    void runAutoReconnect(id)
  }, reconnectDelayMs(attempt))
  reconnectTimers.set(id, timer)
}

/** 执行一次自动重连（复用已记录的 PTY 尺寸；失败后续试由 connectBackend catch 驱动） */
async function runAutoReconnect(id: string) {
  const s = sessions.value.find(x => x.id === id)
  if (!s || manualClosed.has(id)) return
  const size = termSizes.get(id) ?? { cols: 120, rows: 32 }
  await connectBackend(s, size.cols, size.rows)
}

/** 重连：先断开后端会话，再按已记录的 PTY 尺寸重新连接。
 *  终端缓冲不在此时清理——断线快照保留到新 PTY 建连成功（resetSeq 驱动 reset） */
export async function reconnectBackend(id: string) {
  const s = sessions.value.find(x => x.id === id)
  // 空白标签无主机可连：重连/恢复入口一律静默忽略（UI 侧菜单项同步置灰）
  if (!s || isBlankSession(s)) return
  // 用户手动接管：取消等待中的自动重连（立即执行本次）、清零计数与手动旗标
  clearReconnectTimer(id)
  reconnectAttemptMap.delete(id)
  manualClosed.delete(id)
  // 先置 reconnecting：旧会话断开产生的 EXIT 帧据此静默丢弃，不向终端写关闭提示；
  // 同时清掉旧连接断开期间排队的帧，避免新终端 attach 时补发旧输出
  s.retryAt = null
  s.disconnectReason = ''
  setSessionState(id, 'reconnecting')
  pendingFrames.delete(id)
  if (s.backendId && isTauri) {
    // 远程桌面会话不在 SSH 会话表里，要走自己的断开命令
    if (isDesktopSession(s)) {
      await invoke('desktop_disconnect', { backendId: s.backendId }).catch(() => {})
      // **必须清掉前端的桌面状态**：断开会销毁后端的原生渲染视图，但前端还
      // 记着「这个会话有原生视图」。不清的话，重连后的新会话不会去挂原生
      // 视图（isNative 为真 → 只 update 不 attach），而且画布上屏会因为
      // isNative 而直接早退 —— 结果就是**重连后画面全黑**。
      // （画质/缩放变更、自动重连都走这条路。）
      backendIds.delete(id)
      clearDesktop(id)
    } else {
      await invoke('disconnect_session', { sessionId: s.backendId }).catch(() => {})
    }
    forgetSudo(s.backendId)
    s.backendId = undefined
  }
  const size = termSizes.get(id) ?? { cols: 120, rows: 32 }
  void connectBackend(s, size.cols, size.rows)
}

/* ---- 会话管理 ---- */

/* ---- 新建终端窗口（FinalShell Ctrl+Shift+T 语义的空白标签） ----
 * 空白标签 = 一条尚未选择主机的会话：占位 host 仅为满足 Session 结构，
 * 永不发起连接；用户双击主机列表时由 openSession 把激活中的空白标签
 * 原地「转正」为真实主机连接（复用同 id，已挂载的 xterm 实例与画面原样保留）。 */

/** 空白标签占位主机：仅满足 Session.host 类型；id 同时是标签标题 */
const BLANK_HOST: Host = {
  id: '新建窗口',
  user: '',
  ip: '',
  port: 0,
  os: '',
  color: 'blue',
  label: '',
  tag: '',
  status: 'idle',
  lat: null,
  cpu: '',
  mem: '',
  uptime: '',
  group: '',
}

/** 空白标签会话 id 集合（不在 Host 上引入占位字段，从会话侧判定） */
const blankSessionIds = new Set<string>()

export function isBlankSession(s: Session | null | undefined): boolean {
  return !!s && blankSessionIds.has(s.id)
}

/** 新建一个空白终端标签（快捷键 ⌘⇧T / 标签栏右键菜单入口），返回会话 id */
export function openBlankSession(alias = '新建窗口') {
  appView.value = 'workbench'
  const id = crypto.randomUUID()
  blankSessionIds.add(id)
  sessions.value.push({
    id,
    host: BLANK_HOST,
    state: 'idle',
    startedAt: Date.now(),
    disconnectReason: '',
    retryAt: null,
    resetSeq: 0,
    alias,
  })
  activeSessionId.value = id
  return id
}

/** 清空最近连接历史（快速连接列表顶部「清空」按钮） */
export function clearRecentConnections() {
  recentConnections.value = []
  patchUiState({ recentConnections: [] })
}

export function openSession(hostId: string) {
  const host = hosts.value.find(h => h.id === hostId)
  if (!host) return
  if (host.status === 'offline') return
  // 远程桌面（VNC / RDP）：同一台机器通常只允许一个会话（Windows RDP 同用户
  // 独占），再开一个会把前一个踢下线并互相重连。双击时聚焦已有标签而不是新开
  if (isDesktopHost(host)) {
    const existing = sessions.value.find(s => s.host.id === hostId && !isBlankSession(s))
    if (existing) {
      // 聚焦已有会话，并切到工作台——否则留在首页看起来像「点了没反应」
      activeSessionId.value = existing.id
      appView.value = 'workbench'
      // 已断开的会话重连一次：远端会话互斥，断着不重连就再也回不去
      if (existing.state === 'offline' || existing.state === 'idle') {
        void reconnectBackend(existing.id)
      }
      return
    }
  }
  // FinalShell「新建终端窗口」语义：工作台内激活的空白窗口，双击主机直接连进该
  // 窗口，而不是另开一个新标签（复用同 id，已挂载的 xterm 实例与终端画面原样保留）。
  // 仅限本就在工作台的场景——从首页发起连接时用户目光不在那个空白窗口上，
  // 走常规开标签逻辑
  const fromWorkbench = appView.value === 'workbench'
  appView.value = 'workbench'
  const blank = fromWorkbench ? sessions.value.find(s => s.id === activeSessionId.value) : undefined
  if (blank && isBlankSession(blank)) {
    blankSessionIds.delete(blank.id)
    blank.host = host
    blank.state = 'connecting'
    blank.startedAt = Date.now()
    blank.disconnectReason = ''
    const size = termSizes.get(blank.id) ?? termSizeMap.get(blank.id) ?? { cols: 120, rows: 32 }
    void connectBackend(blank, size.cols, size.rows)
    return
  }
  // 同一主机支持多开：每次点击都新建独立标签（连接/终端缓冲/指标缓存均按会话 id 隔离）
  const id = crypto.randomUUID()
  sessions.value.push({
    id, host, state: 'connecting', startedAt: Date.now(),
    disconnectReason: '', retryAt: null, resetSeq: 0, alias: '',
  })
  activeSessionId.value = id
}

/** 主机被编辑（可能改名/替换对象）后，同步更新该主机全部已打开会话的引用 */
export function rehostSession(oldHostId: string, host: Host) {
  for (const s of sessions.value) {
    if (s.host.id === oldHostId) {
      s.host = host
    }
  }
}

/* ============================================================
 * 堡垒机外部连接（ssh:// / sftp:// 链接拉起的不保存会话）
 *
 * 与常规会话的三点不同，全部由 host.external 单一标记驱动：
 * 1. 主机不进 hosts store，因此不落盘、不出现在主机列表，
 *    重启后也不会恢复；
 * 2. 密码只存在于内存（host.password），既不读也不写系统钥匙串；
 * 3. 后端只开一条通道（single_channel），MOTD / 初始化脚本 / 指标 /
 *    端口转发等一切需要额外 exec 子通道的能力在前后端两侧同时关闭。
 * ============================================================ */

/** 后端 external::ExternalLink（camelCase）；password 仅在内存与 IPC 通道中流转 */
export interface ExternalLinkInput {
  sftp: boolean
  user: string
  host: string
  port: number
  password?: string | null
  name?: string | null
}

/** 是否堡垒机拉起的外部连接：所有门禁判断的唯一入口 */
export function isExternalSession(s: Session | null | undefined): boolean {
  return !!s?.host.external
}

/** 打开一条外部连接：合成 Host 直接入 sessions（不经 hosts store 查找）。
 *  标签显示 -newtab / /sessionname= 给的名称，缺省回落 user@host:port。 */
export function openExternalSession(link: ExternalLinkInput): void {
  const addr = `${link.user}@${link.host}:${link.port}`
  const host: Host = {
    id: addr,
    user: link.user,
    ip: link.host,
    port: link.port,
    os: '',
    color: 'cyan',
    // 徽标位（仅主机列表使用，外部连接不进列表）：取主机名首字母
    label: link.host.slice(0, 2).toUpperCase(),
    tag: '外部',
    status: 'idle',
    lat: null,
    cpu: '—',
    mem: '—',
    uptime: '—',
    group: '',
    password: link.password ?? undefined,
    external: link.sftp ? 'sftp' : 'terminal',
  }
  const id = crypto.randomUUID()
  sessions.value.push({
    id,
    host,
    state: 'connecting',
    startedAt: Date.now(),
    disconnectReason: '',
    retryAt: null,
    resetSeq: 0,
    alias: link.name?.trim() ?? '',
  })
  appView.value = 'workbench'
  activeSessionId.value = id
  // sftp:// 没有 PTY，TerminalPane 挂载后不会发起建连——由这里直接连；
  // 尺寸对 SFTP 无意义，用固定值（后端不申请 PTY）
  if (host.external === 'sftp') {
    openDock('sftp')
    const s = sessions.value.find(x => x.id === id)
    if (s) void connectBackend(s, 80, 24)
  }
}

/** 关闭外部会话时抹掉内存里的凭据引用（标签关掉即彻底消失） */
function wipeExternalSecrets(host: Host) {
  if (!host.external) return
  host.password = undefined
  host.keyPassphrase = undefined
}

export function closeSession(id: string) {
  const idx = sessions.value.findIndex(s => s.id === id)
  if (idx === -1) return
  const s = sessions.value[idx]!
  blankSessionIds.delete(id)
  // 关闭标签 = 停止自动重连 + 断开后端会话（触发取消令牌，后台任务退出）
  cancelAutoReconnect(id)
  manualClosed.delete(id)
  if (s.backendId && isTauri) {
    // 远程桌面会话不在 SSH 会话表里：必须走自己的断开命令，
    // 否则远端会话留着不散，下次连同一台会被服务端「另一个用户已连接」踢掉
    if (isDesktopSession(s)) {
      void invoke('desktop_disconnect', { backendId: s.backendId }).catch(() => {})
    } else {
      void invoke('disconnect_session', { sessionId: s.backendId }).catch(() => {})
    }
  }
  forgetSudo(s.backendId)
  // 外部连接：关闭标签即抹掉内存中的凭据引用（不落盘、不写钥匙串）
  wipeExternalSecrets(s.host)
  termSinks.delete(id)
  pendingFrames.delete(id)
  termSizes.delete(id)
  connectGen.delete(id)
  hostInfoMap.delete(id)
  algoMap.delete(id)
  termSizeMap.delete(id)
  metricsMap.value.delete(id)
  netHistMap.value.delete(id)
  clearSessionTunnels(id)
  const timer = resizeTimers.get(id)
  if (timer) { clearTimeout(timer); resizeTimers.delete(id) }
  pendingResize.delete(id)
  lastSentResize.delete(id)
  desktopConnecting.delete(id)
  // 远程桌面：标签关掉后画布与远端画面状态一并清掉（否则留在内存里）
  if (isDesktopSession(s)) {
    backendIds.delete(id)
    clearDesktop(id)
  }
  sessions.value.splice(idx, 1)
  if (activeSessionId.value === id) {
    const rest = sessions.value
    // 关闭最后一个 Tab 留在工作台空态，不回首页
    activeSessionId.value = rest.length ? rest[rest.length - 1]!.id : null
  }
}

/* ---- 批量关闭（全部复用 closeSession，禁止另写清理路径） ---- */

/** 关闭某主机的全部会话（同一主机可多开，删除主机时逐条关闭）；返回关闭数量 */
export function closeHostSessions(hostId: string): number {
  const ids = sessions.value.filter(s => s.host.id === hostId).map(s => s.id)
  ids.forEach(closeSession)
  return ids.length
}

/** 关闭除 id 外的全部会话；完成后激活 id */
export function closeOtherSessions(id: string) {
  const targets = sessions.value.filter(s => s.id !== id).map(s => s.id)
  targets.forEach(closeSession)
  activeSessionId.value = id
}

/** 关闭 id 左侧（按当前标签顺序）全部会话 */
export function closeSessionsToLeft(id: string) {
  const idx = sessions.value.findIndex(s => s.id === id)
  if (idx <= 0) return
  sessions.value.slice(0, idx).map(s => s.id).forEach(closeSession)
}

/** 关闭 id 右侧全部会话 */
export function closeSessionsToRight(id: string) {
  const idx = sessions.value.findIndex(s => s.id === id)
  if (idx < 0) return
  sessions.value.slice(idx + 1).map(s => s.id).forEach(closeSession)
}

/** 关闭全部 offline 标签；返回实际关闭数量（toast 用）。
 *  idle 态不属于"已断开"，不会被清理。 */
export function closeDisconnectedSessions(): number {
  const targets = sessions.value.filter(s => s.state === 'offline').map(s => s.id)
  targets.forEach(closeSession)
  return targets.length
}

/** 关闭全部标签，进入工作台空态 */
export function closeAllSessions() {
  sessions.value.map(s => s.id).forEach(closeSession)
}

/** 设置标签别名；空字符串 "" 表示清除别名，UI 回落展示 host.id。 */
export function setSessionAlias(sessionId: string, alias: string) {
  const item = sessions.value.find(s => s.id === sessionId)
  if (!item) return
  item.alias = alias
}

/* ---- 复制会话 ---- */

/** 进行中的复制会话源会话 id 集合（前端互斥，防止快速连点并发创建） */
const duplicating = new Set<string>()
const DUPLICATE_TIMEOUT_MS = 8000

/** 查询某源会话是否有进行中的复制请求（菜单项 disabled 判断用） */
export function isDuplicating(sourceSessionId: string): boolean {
  return duplicating.has(sourceSessionId)
}

/** 复制会话：基于源会话 id，创建全新独立会话，返回新 sessionId。
 *  新会话立即以 connecting 态加入 sessions；终端组件挂载后 attachTerminal
 *  自动发起 connectBackend，成功转 online，失败转 offline。
 *  并发保护：duplicating 集合互斥；8s setTimeout 兜底防止 IPC 异常导致
 *  finally 不执行、菜单项永久置灰。 */
export async function duplicateSession(sourceSessionId: string): Promise<string | null> {
  if (duplicating.has(sourceSessionId)) return null
  duplicating.add(sourceSessionId)
  const timer = setTimeout(() => duplicating.delete(sourceSessionId), DUPLICATE_TIMEOUT_MS)
  try {
    const source = sessions.value.find(s => s.id === sourceSessionId)
    // 空白标签无主机可复制（菜单项已置灰，此处为绕过 UI 的调用兜底）
    if (!source || isBlankSession(source)) return null
    const newId = crypto.randomUUID()
    sessions.value.push({
      id: newId,
      host: source.host,
      state: 'connecting',
      startedAt: Date.now(),
      disconnectReason: '',
      retryAt: null,
      resetSeq: 0,
      // 继承源会话别名：源有别名则复制别名（与源同名，用户可自行重命名区分）；
      // 源无别名则 alias 为空，UI 回落展示 host.id（与源一致）。
      alias: source.alias,
    })
    activeSessionId.value = newId
    appView.value = 'workbench'
    return newId
  } finally {
    clearTimeout(timer)
    duplicating.delete(sourceSessionId)
  }
}

export function setSessionState(id: string, state: SessionState) {
  const s = sessions.value.find(x => x.id === id)
  if (s) s.state = state
}

/**
 * 断开连接：仅断开后端 SSH 会话，保留标签页、终端画面与输入冻结态（区别于 closeSession 关标签）。
 * 同时是自动重连的手动取消入口：等待退避期间（无 backendId）调用也生效。
 * 主动 disconnect 后后端不会再推 EXIT 帧（取消令牌直接终止转发循环），
 * 因此本地同步置 offline；不向终端写入任何字节，断线画面作为静态快照保留，
 * 登记手动旗标抑制在途残留 EXIT，之后可通过重连（reconnectBackend）恢复。
 * 返回 true 表示会话存在且已处理（已在线或处于重连等待）。
 */
export async function disconnectSession(id: string): Promise<boolean> {
  const s = sessions.value.find(x => x.id === id)
  if (!s) return false
  // 登记手动旗标并取消自动重连（含等待中的定时器），任何残留 EXIT 都不会再触发重连
  cancelAutoReconnect(id, true)
  // 代次 +1：在途 connect_ssh 即使随后成功/失败也按孤儿处理
  connectGen.set(id, (connectGen.get(id) ?? 0) + 1)
  if (s.backendId && isTauri) {
    const backendId = s.backendId
    s.backendId = undefined // 立即置空：断开的转发循环残留的 EXIT 帧不会重复处理
    forgetSudo(backendId)
    if (isDesktopSession(s)) {
      // 远程桌面会话：断开桌面后端并清掉本地画面状态
      backendIds.delete(id)
      clearDesktop(id)
      try {
        await invoke('desktop_disconnect', { backendId })
      } catch (e) {
        console.warn('desktop_disconnect 失败:', e)
      }
    } else {
      try {
        await invoke('disconnect_session', { sessionId: backendId })
      } catch (e) {
        console.warn('disconnect_session 失败:', e)
      }
    }
  }
  s.retryAt = null
  s.disconnectReason = '你已断开连接'
  setSessionState(id, 'offline')
  return true
}

/* ---- GPU 指标（0x06 帧 gpus[]；字段与后端 GpuItemPayload 对应，snake_case） ---- */
/** 单卡 GPU 指标（nvidia-smi --query-gpu；无 GPU 主机 gpus 为空数组，侧栏区块自动隐藏） */
export interface GpuMetricsData {
  /** 卡序号（nvidia-smi index） */
  index: number
  /** 型号名 */
  name: string
  /** 核心利用率 % */
  util: number
  /** 显存已用（字节） */
  mem_used: number
  /** 显存总量（字节） */
  mem_total: number
  /** 核心温度 °C */
  temp: number
  /** 当前功耗 W */
  power: number
  /** 功耗上限 W（0 表示不支持/未知，UI 隐藏功耗） */
  power_limit: number
}

/* ---- 左栏动态指标采集（0x06）：可见性门控启停 + 心跳续约 ---- */

/** 心跳间隔；后端 30s TTL（超时只休眠不自杀，前端回来即自动恢复），5s 续约留足余量 */
export const METRICS_HEARTBEAT_MS = 5000

/** 当前主机指标采集间隔（毫秒）：读全局设置，夹取 1~10s，与后端 clamp 保持一致 */
function metricsIntervalMs(): number {
  const sec = Math.min(10, Math.max(1, Math.round(savedSettings.metricsInterval) || 2))
  return sec * 1000
}

/** 启动指定后端会话的周期采集（幂等，后端重复 start 会先停旧任务）。
 *  iface 为默认路由网卡（0x05 已采集），网络计数优先取它；缺省后端汇总非 lo 网卡。
 *  intervalMs 由调用方（监控面板门控）传入以便设置变更时热重启。 */
export async function startMetrics(
  backendId: string,
  iface?: string | null,
  intervalMs?: number,
) {
  if (!isTauri) return
  try {
    await invoke('start_metrics', {
      sessionId: backendId,
      intervalMs: intervalMs ?? metricsIntervalMs(),
      iface: iface || null,
    })
  } catch (e) {
    console.warn('start_metrics 失败:', e)
  }
}

/** 停止周期采集（监控面板隐藏/切换会话时即时释放 exec 通道） */
export async function stopMetrics(backendId: string) {
  if (!isTauri) return
  try {
    await invoke('stop_metrics', { sessionId: backendId })
  } catch (e) {
    console.warn('stop_metrics 失败:', e)
  }
}

/** 心跳续约，维持后端采集任务存活 */
export function metricsHeartbeat(backendId: string) {
  if (!isTauri) return
  void invoke('metrics_heartbeat', { sessionId: backendId }).catch(() => {})
}

/** 进程弹窗订阅开关：打开才随帧推全量进程，关闭回到 Top 榜（见后端 metrics_procs_full） */
export function metricsProcsFull(backendId: string, on: boolean) {
  if (!isTauri) return
  void invoke('metrics_procs_full', { sessionId: backendId, on }).catch(() => {})
}

/**
 * 磁盘 IO 页签订阅开关：打开后每轮多夹带一段 `diskstats` + cgroup `io.stat`，
 * 关闭即回到零开销（见后端 metrics_io_on）。开关状态存在后端会话上，
 * 面板折叠导致采集重启后仍按上次订阅继续采。
 */
export function metricsIoOn(backendId: string, on: boolean) {
  if (!isTauri) return
  void invoke('metrics_io_on', { sessionId: backendId, on }).catch(() => {})
}

/**
 * 磁盘 IO 弹窗订阅开关：打开后 0x06 帧的 io.all 才带全量服务列表，
 * 关闭即回到截断榜单（见后端 metrics_io_full）。
 */
export function metricsIoFull(backendId: string, on: boolean) {
  if (!isTauri) return
  void invoke('metrics_io_full', { sessionId: backendId, on }).catch(() => {})
}
