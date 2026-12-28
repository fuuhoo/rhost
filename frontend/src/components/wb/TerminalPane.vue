<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { Terminal } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import { SearchAddon } from '@xterm/addon-search'
import { WebglAddon } from '@xterm/addon-webgl'
import { WebLinksAddon } from '@xterm/addon-web-links'
import { openUrl } from '@tauri-apps/plugin-opener'
import { invoke } from '@tauri-apps/api/core'
import { readText, writeText } from '@tauri-apps/plugin-clipboard-manager'
import '@xterm/xterm/css/xterm.css'
import AppLogo from '../AppLogo.vue'
import ContextMenu, { type MenuItem } from './ContextMenu.vue'
import { toast } from '../../composables/useToast'
import { registerTerm, unregisterTerm } from '../../lib/termRegistry'
import { termFindTick } from '../../lib/uiBus'
import { ENTER_LABEL, MOD, comboParts, fmtCombo } from '../../lib/keyHint'
import { addToAiChat } from '../../stores/aiQuote'
import { hosts } from '../../stores/hosts'
import { clampBgImgBlur, clampBgImgOpacity, resolveTerminalFontFamily, savedSettings, termBgImageTint, termPalette } from '../../stores/settings'
import { resolveTermBgImage } from '../../lib/termThemes'
import {
  activeReconnectAttempt, activeSession, activeSessionId, appView, attachTerminal,
  terminalSessions,
  autoReconnectDelayMs, clearRecentConnections, detachTerminal, disconnectSession, isBlankSession,
  openSession, recentConnections, reconnectBackend,
  reconnectTick, resizeTerminal, sendInput, sessions,
} from '../../stores/session'
import type { Session, SessionState } from '../../stores/session'
import type { HostStatus } from '../../types'

/* ============================================================
 * xterm.js 真实终端：每会话一个 Terminal 实例
 * 数据流：后端 Channel 帧 → attachTerminal 注册的 sink → term.write
 *         term.onData（键盘原始字节）→ sendInput → write_terminal
 * ============================================================ */

interface TermInst {
  term: Terminal
  fit: FitAddon
  search: SearchAddon
  /** WebGL 渲染器实例；null 表示使用 xterm 内置（DOM）渲染 */
  webgl: WebglAddon | null
  /** 上下文丢失后置 true：回退内置渲染，直到改设置才重试（避免黑屏循环） */
  webglBlocked?: boolean
  disposables: Array<{ dispose(): void }>
}

/** 会话 id → xterm 实例（非响应式，避免深度代理开销） */
const termInsts = new Map<string, TermInst>()
/** 会话 id → 挂载容器元素 */
const termEls = new Map<string, HTMLElement>()

const wrapEl = ref<HTMLElement | null>(null)
let resizeObs: ResizeObserver | null = null

/** 终端可见高度下限（px）：低于此值 fit 会算出非法 rows（行高约 17px + 8px 呼吸边） */
const MIN_FIT_HEIGHT = 30
/** 悬浮工具条所需最小高度（top 12 + 工具条 32 = 44）：低于此值时工具条若照常
 *  绝对定位，会溢出 0 高容器落在 Dock 头部上，拦截 Dock 的关闭/收起按钮 */
const TERM_TOOLS_MIN_HEIGHT = 44
/** 广播条所需最小高度（bottom 12 + bar 约 46 = 58）：同上，空间不足时溢出
 *  会横跨在 Dock 头部上 */
const BCAST_MIN_HEIGHT = 58
/** 工具条与广播条垂直共存所需高度：两者占位之和；低于此值且广播开启时
 *  垂直区间交叠（广播条会盖住工具条），工具条应让位给广播模式 */
const FLOAT_COEXIST_MIN_HEIGHT = TERM_TOOLS_MIN_HEIGHT + BCAST_MIN_HEIGHT
/** 当前容器是否有足够空间显示悬浮工具条/广播条（Dock 上拖覆盖终端时为 false） */
const termSpaceEnough = ref(true)
const bcastSpaceEnough = ref(true)
/** 当前容器高度是否够工具条与广播条垂直共存 */
const floatCoexistEnough = ref(true)

/** 安全 fit：Dock 上拖覆盖终端时容器高度不足一行，跳过以避免 xterm resize 到
 *  rows<=0；行列保持原值，拉回可见高度后由 ResizeObserver 补 fit 并经 onResize 同步远端 */
function safeFit(id: string) {
  if (wrapEl.value && wrapEl.value.clientHeight < MIN_FIT_HEIGHT) return
  termInsts.get(id)?.fit.fit()
}

/* ---- 粘贴保护（pasteGuard）----
 * 终端粘贴的换行 = 立即回车执行，剪贴板可被网页"投毒"（显示与实际内容不符、
 * 夹带伪造的 bracketed-paste 结束标记 \x1b[201~ 提前逃逸、藏 ESC 控制序列）。
 * 拦截策略见 mountTerminal 内 onPaste；此处是检测规则与确认弹窗状态。 */

/** 待确认的粘贴内容；pasteGuardSession 为触发拦截的会话 id */
const pasteGuardOpen = ref(false)
const pasteGuardText = ref('')
let pasteGuardSession = ''

/** 危险控制字符：C0 中除 \t \n \r 外全部 + DEL（\x1b 转义序列、\x03 中断、\x7f 等） */
// eslint-disable-next-line no-control-regex
const PASTE_CTRL_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/

/** 是否需要拦截确认：多行（\n 与 \r 都按"回车=立即执行"对待）或含危险控制字符。
 *  弹窗副标题为统一文案，不区分具体原因——内容本身会在预览区完整展示。 */
function pasteNeedsGuard(text: string): boolean {
  return /\r\n|\r|\n/.test(text) || PASTE_CTRL_RE.test(text)
}

/** 预览文本：控制字符转 U+2400 控制图片（␛␃…）便于肉眼识别，\t \n 保持原样 */
function visibleCtrl(s: string): string {
  // eslint-disable-next-line no-control-regex
  return s.replace(/[\x00-\x1f\x7f]/g, m => {
    const c = m.charCodeAt(0)
    if (c === 0x09 || c === 0x0a) return m
    return String.fromCharCode(0x2400 + c)
  })
}

/** 弹窗预览：最多 8 行，超出折叠 */
const PASTE_PREVIEW_LINES = 8
const pastePreview = computed(() => {
  const lines = visibleCtrl(pasteGuardText.value).split('\n')
  return lines.length <= PASTE_PREVIEW_LINES
    ? lines
    : [...lines.slice(0, PASTE_PREVIEW_LINES), `… 共 ${lines.length} 行`]
})

/** 确认粘贴：经 term.paste() 发送——与浏览器 paste 事件走同一 xterm 内部
 *  路径（\n→\r 归一化 + bracketed paste 包裹），远端 shell 体验与直接粘贴一致 */
function confirmPasteGuard() {
  pasteGuardOpen.value = false
  const text = pasteGuardText.value
  const inst = termInsts.get(pasteGuardSession)
  pasteGuardText.value = ''
  if (!text || !inst) return
  inst.term.paste(text)
  inst.term.focus()
}

/** 取消：丢弃暂存内容，不向远端发送任何字节 */
function cancelPasteGuard() {
  pasteGuardOpen.value = false
  pasteGuardText.value = ''
}

/** 弹窗打开期间接管 Esc（取消）/ Enter（确认），capture + stopPropagation
 *  防止按键穿透到底下终端被远端 shell 收到 */
function onPasteGuardKey(e: KeyboardEvent) {
  if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); cancelPasteGuard() }
  else if (e.key === 'Enter') { e.preventDefault(); e.stopPropagation(); confirmPasteGuard() }
}
watch(pasteGuardOpen, open => {
  if (open) window.addEventListener('keydown', onPasteGuardKey, true)
  else window.removeEventListener('keydown', onPasteGuardKey, true)
})

/** 统一粘贴入口（快捷键事件 / 右键 paste 模式 / 菜单"粘贴"项共用）：
 *  开启保护且内容有风险时转确认弹窗，否则直接经 term.paste() 发送 */
function pasteWithGuard(id: string, text: string) {
  if (!text) return
  if (savedSettings.pasteGuard && pasteNeedsGuard(text)) {
    pasteGuardText.value = text
    pasteGuardSession = id
    pasteGuardOpen.value = true
    return
  }
  termInsts.get(id)?.term.paste(text)
}

/** 取选区文本（按设置修剪行尾空白，与 copy 事件路径同规则） */
function selectionText(term: Terminal): string {
  const raw = term.getSelection()
  return savedSettings.trimOnCopy ? raw.replace(/[ \t]+$/gm, '') : raw
}

/* ---- 终端右键菜单（复用 SFTP 的 ContextMenu 组件）---- */

const termMenuOpen = ref(false)
const termMenuPos = ref({ x: 0, y: 0 })
const termMenuItems = ref<MenuItem[]>([])

const ICON_COPY = 'M9 9h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H11a2 2 0 0 1-2-2V9zM5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1'
const ICON_PASTE = 'M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2M9 2h6a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1z'
/** AI 对话图标：聊天气泡 */
const ICON_AI = 'M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8v.5z'
const ICON_CLEAR = 'M18 6L6 18M6 6l12 12'
const ICON_SELECT = 'M8 3H5a2 2 0 0 0-2 2v3m18 0V5a2 2 0 0 0-2-2h-3m0 18h3a2 2 0 0 0 2-2v-3M3 16v3a2 2 0 0 0 2 2h3'

function copySelection(id: string) {
  const inst = termInsts.get(id)
  const text = inst ? selectionText(inst.term) : ''
  if (!text) return
  writeText(text).catch(err => {
    console.error('[clipboard] writeText failed', err)
    toast('复制失败：剪贴板不可用', 'warn')
  })
}

function pasteFromClipboard(id: string) {
  readText().then(text => {
    if (text) pasteWithGuard(id, text)
  }).catch(err => {
    console.error('[clipboard] readText failed', err)
    toast('无法读取剪贴板', 'warn')
  })
}

/** 打开终端右键菜单（每次重建动作项，复制项随选区有无禁用） */
function openTermMenu(id: string, x: number, y: number) {
  const inst = termInsts.get(id)
  if (!inst) return
  termMenuItems.value = [
    { label: '复制', icon: ICON_COPY, shortcut: fmtCombo('⌘C'), disabled: !inst.term.hasSelection(), action: () => copySelection(id) },
    { label: '粘贴', icon: ICON_PASTE, shortcut: fmtCombo('⌘V'), action: () => pasteFromClipboard(id) },
    { divider: true },
    {
      label: '添加到 AI 对话', icon: ICON_AI, disabled: !inst.term.hasSelection(),
      action: () => {
        const text = inst.term.getSelection()
        if (!text.trim()) return
        addToAiChat(text)
        toast('已添加到 AI 对话', 'ok', 1500)
      },
    },
    { divider: true },
    { label: '清屏', icon: ICON_CLEAR, shortcut: fmtCombo(savedSettings['key.clear']), action: () => inst.term.clear() },
    { label: '全选', icon: ICON_SELECT, shortcut: fmtCombo('⌘A'), action: () => inst.term.selectAll() },
  ]
  termMenuPos.value = { x, y }
  termMenuOpen.value = true
}

/** xterm 合法光标样式；settings 中为 string，归一化同时兜底持久化脏值 */
type TermCursorStyle = 'block' | 'bar' | 'underline'
function resolveCursorStyle(v: string): TermCursorStyle {
  return v === 'block' || v === 'underline' ? v : 'bar'
}

/** 字重设置（字符串 '300'~'700'）→ xterm 合法值；非法时回退 normal */
function resolveFontWeight(v: string): number | 'normal' {
  const n = Number(v)
  return Number.isFinite(n) && n >= 1 && n <= 1000 ? n : 'normal'
}

/** 行高百分比（100~200）→ xterm 倍数；xterm 要求 >=1，clamp 兜底脏值 */
function resolveLineHeight(percent: number): number {
  return Math.max(1, percent / 100)
}

/** xterm 主题对象：逐值取自「配色方案 × 背景颜色」解析出的当前配色
 *  （lib/termThemes.ts，默认为 FinalShell 经典方案 + 深蓝底）。
 *  background 恒为透明——底色由容器上的 --term-surface 提供，才能继续走
 *  「背景不透明度」的玻璃混合；cursorAccent 与 black/brightBlack 已在各方案里
 *  按其底色校准（方块光标下的字符、vim 状态栏、ls 目录色都要仍读得清）。
 *  ⚠ 光靠这里透明不够：xterm 自带样式把 .xterm-viewport 写死成 #000，它盖在整块
 *  终端区上，主题里的 background 只落到其子节点的内联样式。style.css 里那条
 *  `.term-instance .xterm-viewport{background-color:transparent}` 才是底色生效的地方。 */
function xtermTheme() {
  const p = termPalette.value
  return {
    background: '#00000000',
    foreground: p.foreground,
    cursor: p.cursor,
    cursorAccent: p.cursorAccent,
    selectionBackground: p.selectionBackground,
    ...p.ansi,
  }
}

// 配色方案变更（含 auto 下界面主题切换）：批量热更新已挂载实例
// （xterm options.theme 支持 readonly 覆写；未挂载实例在 mountTerminal 构造时取现值）
watch(termPalette, () => {
  for (const inst of termInsts.values()) inst.term.options.theme = xtermTheme()
})

/** 容器底色随配色走：--term-surface 挂在本组件根节点，向 .term-stage /
 *  .term-instance 继承；未设置时 style.css 回退到 --term-bg（首帧与终端外表面）。
 *  开背景图片时「背景颜色」不再掺进来（墨色另按图片亮度选深浅，见 termInkBg），
 *  衬底改用图片自身的平均色（termBgImageTint）——垫窗口玻璃会把深蓝壁纸洗成灰膜；
 *  测出前暂用透明。图片地址与浓度两个变量由 .term-bgimg 图层消费。 */
const bgImageOn = computed(() => savedSettings.termBgImageOn && !!savedSettings.termBgImage)
const termSurface = computed(() => {
  const tint = termBgImageTint()
  const s: Record<string, string> = { '--term-surface': bgImageOn.value ? tint ?? 'transparent' : termPalette.value.background }
  if (bgImageOn.value) {
    s['--term-bg-image'] = `url("${resolveTermBgImage(savedSettings.termBgImage)}")`
    s['--term-bg-img-a'] = String(clampBgImgOpacity(savedSettings.termBgImageOpacity) / 100)
    s['--term-bg-img-blur'] = `${clampBgImgBlur(savedSettings.termBgImageBlur)}px`
  }
  return s
})

/* ---- 渲染后端（设置 → 终端 → 渲染）----
 * xterm 6 内置只有 DOM 渲染器，GPU 加速靠 @xterm/addon-webgl 挂载/卸载实现：
 * gpuAccel 关闭 → 强制内置渲染（花屏兜底）；renderer=webgl 且未关加速 → 挂 WebGL。
 * 老配置里的 webgpu/canvas 等值不在候选中，按内置渲染处理。 */
function wantWebgl(): boolean {
  return !!savedSettings.gpuAccel && savedSettings.renderer === 'webgl'
}

/** 仅活跃 tab 且工作台可见时才值得持有 GPU 上下文；隐藏 tab/回首页释放显存 */
function webglAllowed(id: string): boolean {
  return wantWebgl() && !termInsts.get(id)?.webglBlocked
    && id === activeSessionId.value && appView.value === 'workbench'
}

function applyRenderer(id: string, inst: TermInst) {
  const want = webglAllowed(id)
  if (want && !inst.webgl) {
    const addon = new WebglAddon()
    // WebGL 上下文丢失（休眠/驱动重置/显存不足）时主动卸载回退内置渲染，
    // 否则 xterm 会停在黑屏；卸载后保持到下次改设置或新终端为止
    addon.onContextLoss(() => {
      addon.dispose()
      inst.webgl = null
      inst.webglBlocked = true
    })
    inst.term.loadAddon(addon)
    inst.webgl = addon
  } else if (!want && inst.webgl) {
    inst.webgl.dispose()
    inst.webgl = null
  }
}

// 改设置即时生效于已开终端（term.dispose 会回收加载的 addon，无需单独清理）
watch(() => `${savedSettings.gpuAccel}|${savedSettings.renderer}`, () => {
  for (const [id, inst] of termInsts) { inst.webglBlocked = false; applyRenderer(id, inst) }
})

// 切 tab / 进出工作台：隐藏方释放 webgl、可见活跃方重挂（xterm 实例与回看保留）
watch([activeSessionId, appView], async () => {
  await nextTick()
  for (const [id, inst] of termInsts) applyRenderer(id, inst)
})

/** v-for 容器 ref 收集 */
function setTermEl(id: string, el: Element | null) {
  if (el instanceof HTMLElement) {
    termEls.set(id, el)
    // 模板容器就绪即补挂载：覆盖 watch(activeSessionId) 之外的时机
    // （恢复会话 / 首次进入工作台时 watch 已错过赋值，容器渲染才是可靠锚点）
    if (id === activeSessionId.value) mountTerminal(id)
  } else {
    termEls.delete(id)
  }
}

/** 为会话创建 xterm 实例并发起后端连接（幂等） */
function mountTerminal(id: string) {
  if (termInsts.has(id)) return
  const el = termEls.get(id)
  if (!el) return

  const term = new Terminal({
    cursorBlink: savedSettings.cursorBlink,
    cursorStyle: resolveCursorStyle(savedSettings.cursorStyle),
    fontSize: savedSettings.fontSize,
    fontFamily: resolveTerminalFontFamily(savedSettings.fontFamily),
    lineHeight: resolveLineHeight(savedSettings.lineHeight),
    fontWeight: resolveFontWeight(savedSettings.fontWeight),
    // 回滚缓冲行数读设置（xterm 构造参数，仅对新建终端生效）；clamp 非负兜底
    scrollback: Math.max(0, Math.trunc(savedSettings.scrollback) || 0),
    allowTransparency: true,
    macOptionIsMeta: false,
    theme: xtermTheme(),
  })
  const fit = new FitAddon()
  term.loadAddon(fit)
  // 终端内查找（⌘F / 命令面板唤起）：每实例一个 SearchAddon，命中数只回送给
  // 当前活动会话的查找条
  const search = new SearchAddon()
  term.loadAddon(search)
  const resultsDisp = search.onDidChangeResults(e => {
    if (activeSessionId.value === id) findResult.value = { index: e.resultIndex, count: e.resultCount }
  })
  // 自动识别终端文本里的 http(s) 链接（hover 下划线，按住 Ctrl/⌘ 点击才打开）。
  // 不再「点一下就跳」：链接文字经常和复制、选词、光标定位打架，裸点一律让给终端本来的
  // 行为。handler 必须走 Tauri opener 调系统浏览器——插件默认的 window.open
  // 在 Tauri WebView 内不可靠；插件正则仅匹配 http(s) 且经 URL 校验。
  term.loadAddon(new WebLinksAddon((ev: MouseEvent, uri) => {
    if (!ev.ctrlKey && !ev.metaKey) {
      // 裸点一下不打开，给一句提示：之前点一下就跳浏览器，太容易误触
      toast(`按住 ${MOD} 再点击打开链接`, 'info', 1800)
      return
    }
    openUrl(uri).catch((err: unknown) => {
      console.error('[opener] openUrl failed for', uri, err)
      toast(`无法打开链接：${err instanceof Error ? err.message : String(err)}`, 'warn')
    })
  }))
  term.open(el)

  // Windows / Linux 上的 Ctrl+C 复制：xterm 默认把 Ctrl+C 当成 ETX（向远端发 SIGINT），
  // 并且自己 preventDefault 掉 keydown，浏览器原生的 copy 事件根本不会触发——有选区时
  // 按 Ctrl+C 既没复制出去、还顺手打断了远端进程。这里接管：有选区就复制并拦下 ETX，
  // 没选区照旧发 SIGINT（与 Windows Terminal 等终端一致）；Ctrl+Shift+C 无论有无选区都只做
  // 复制、不发字节。macOS 的 ⌘C 由浏览器原生 copy 事件接管（含 trimOnCopy 修剪），不归这里管。
  term.attachCustomKeyEventHandler((e: KeyboardEvent) => {
    if (e.type !== 'keydown') return true
    if (!e.ctrlKey || e.metaKey || e.altKey) return true
    if (e.key.toLowerCase() !== 'c') return true
    if (!e.shiftKey && !term.hasSelection()) return true
    if (term.hasSelection()) copySelection(id)
    e.preventDefault()
    return false
  })
  // 注册到模块级注册表：AI 面板（App 层）读终端缓冲组装会话上下文用
  registerTerm(id, term)
  // open 后根元素必然存在，提前取出供监听注册/清理使用
  const screenEl: HTMLElement = term.element!

  // 键盘原始字节 → 后端 PTY（先绑定再 fit，fit 触发的尺寸事件也能被捕获）
  term.onData(data => sendInput(id, data))
  // xterm 尺寸变化（fit 计算出新行列）→ window-change 同步远端 PTY
  // 订阅挂在 term 上，term.dispose() 时自动回收，无监听泄漏
  term.onResize(({ cols, rows }) => resizeTerminal(id, cols, rows))

  // 复制时去除行尾空格：在 capture 阶段接管 copy 事件，先于 xterm 内部 bubble
  // 阶段的 copy handler（它写入未修剪的选区文本）。快捷键 Ctrl/⌘+C 与右键原生
  // 菜单的“复制”都会触发本事件；无选区或设置关闭时放行，不影响无选区 Ctrl+C
  // 向远端发送 ETX 中断信号。
  const onCopy = (ev: ClipboardEvent): void => {
    if (!savedSettings.trimOnCopy || !term.hasSelection()) return
    const trimmed = term.getSelection().replace(/[ \t]+$/gm, '')
    ev.stopPropagation()
    ev.preventDefault()
    ev.clipboardData?.setData('text/plain', trimmed)
  }
  screenEl.addEventListener('copy', onCopy, true)

  // 粘贴保护：capture 阶段先于 xterm 内部 paste handler（bubble 阶段）检查剪贴板
  // 原文，发现多行（回车会被 shell 立即执行）或危险控制字符（可伪造 bracketed
  // paste 结束标记、篡改终端状态）时弹窗确认；确认后经 term.paste() 走 xterm
  // 正常 bracketed-paste 流程发送，取消则不向远端发送任何字节。
  const onPaste = (ev: ClipboardEvent): void => {
    const text = ev.clipboardData?.getData('text/plain')
    if (!text) return
    ev.preventDefault()
    ev.stopPropagation()
    // 统一入口：保护开启且有风险 → 确认弹窗；否则 term.paste() 直接发送
    //（与 xterm 内部 paste handler 同一内部路径，bracketed-paste 语义不变）
    pasteWithGuard(id, text)
  }
  screenEl.addEventListener('paste', onPaste, true)

  // 右键行为（设置 rightClick）：menu 模式弹自定义菜单（阻止原生菜单）；
  // paste 模式为 PuTTY/X11 惯例——右键直接粘贴剪贴板内容
  const onCtxMenu = (ev: MouseEvent): void => {
    ev.preventDefault()
    ev.stopPropagation()
    if (savedSettings.rightClick !== 'menu') {
      pasteFromClipboard(id)
      return
    }
    openTermMenu(id, ev.clientX, ev.clientY)
  }
  screenEl.addEventListener('contextmenu', onCtxMenu, true)

  termInsts.set(id, {
    term, fit, search, webgl: null,
    disposables: [
      resultsDisp,
      { dispose: () => screenEl.removeEventListener('copy', onCopy, true) },
      { dispose: () => screenEl.removeEventListener('paste', onPaste, true) },
      { dispose: () => screenEl.removeEventListener('contextmenu', onCtxMenu, true) },
    ],
  })
  safeFit(id)
  // 按当前设置与可见性决定是否挂 GPU 渲染器（新实例创建时是内置渲染）
  applyRenderer(id, termInsts.get(id)!)

  // 注册数据回调（sink）并触发后端 SSH 连接；connect 时带上当前终端尺寸
  attachTerminal(id, bytes => term.write(bytes), term.cols, term.rows)
  term.focus()
}

/** 光标设置（样式/闪烁）变更 → 实时应用到全部已有终端实例。
 *  xterm 渲染器内部监听这两个选项变化并自动刷新光标行，无需重挂载；
 *  远端程序经 DECSCUSR 设置的临时光标样式（vim 等）优先级更高，不受影响。 */
watch(
  () => [savedSettings.cursorStyle, savedSettings.cursorBlink] as const,
  ([style, blink]) => {
    for (const inst of termInsts.values()) {
      inst.term.options.cursorStyle = resolveCursorStyle(style)
      inst.term.options.cursorBlink = blink
    }
  },
)

/** 字体设置（族/字号/行高/字重）变更 → 实时应用到全部已有终端实例。
 *  字符尺寸变化后必须重新 fit：xterm 内部重绘沿用旧行列，fit 按容器像素
 *  重算容量，行列变化再经 term.onResize 同步远端 PTY window-change；
 *  隐藏 Tab 无法 fit（容器 0 高），由切回时 watch(activeSessionId) 的 safeFit 补算。
 *  先等首选字体加载完成再写选项，避免首次测量落到回退字体造成行列误差。 */
watch(
  () => [savedSettings.fontFamily, savedSettings.fontSize, savedSettings.lineHeight, savedSettings.fontWeight] as const,
  async ([family, size, lh, weight]) => {
    const cssFamily = resolveTerminalFontFamily(family)
    await document.fonts.load(`${size}px ${cssFamily}`).catch(() => {})
    for (const inst of termInsts.values()) {
      inst.term.options.fontFamily = cssFamily
      inst.term.options.fontSize = size
      inst.term.options.lineHeight = resolveLineHeight(lh)
      inst.term.options.fontWeight = resolveFontWeight(weight)
    }
    await nextTick()
    const id = activeSessionId.value
    if (id) safeFit(id)
  },
)

/** 销毁已关闭会话的 xterm 实例（后端断开在 closeSession 中处理） */
watch(
  () => sessions.value.map(s => s.id),
  ids => {
    for (const [id, inst] of termInsts) {
      if (!ids.includes(id)) {
        // 先移除自定义监听（copy capture），再 dispose xterm
        for (const d of inst.disposables) d.dispose()
        unregisterTerm(id)
        inst.term.dispose()
        termInsts.delete(id)
        termEls.delete(id)
      }
    }
  },
)

watch(activeSessionId, async id => {
  if (!id) return
  await nextTick()
  mountTerminal(id)
  // 切回已存在的 Tab：容器从 display:none 恢复，需要重新计算尺寸并聚焦。
  // Dock 覆盖终端（容器高度不足一行）时 safeFit 自动跳过，拉回后补 fit
  safeFit(id)
  termInsts.get(id)?.term.focus()
})

watch(reconnectTick, () => {
  const id = activeSessionId.value
  if (id) void reconnectBackend(id)
})

/* ============================================================
 * 断线快照 / 顶部状态条
 *
 * 断线瞬间不向终端写任何字节，屏幕停留在最后一帧（含 Vim alt buffer 静态
 * 快照），键盘输入由 sendInput 在 store 层按 state 冻结。
 *
 * 连接中/退避/尝试/离线终态/成功闪现统一用终端顶部 28px 状态条承载：
 * 真实占位但不遮罩，终端始终清晰可见、可滚轮回看、可框选复制。
 *
 * 建连成功时 store 自增该会话 resetSeq，这里收到变化才 term.reset()——
 * 旧快照在此刻被清掉，随后到达的全新 PTY 首帧构成干净 shell 提示符。
 * ============================================================ */
type RcPhase = 'connecting' | 'waiting' | 'trying' | 'offline'

interface RcVm {
  phase: RcPhase
  title: string
  /** offline 时的断线原因（状态条上以弱化文本显示，过长省略） */
  reason?: string
  attempt: number
  /** 进度条形态：shrink=退避倒计时收缩；slide=尝试中不定滑动；none=离线无进度 */
  bar: 'shrink' | 'slide' | 'none'
}

const rc = computed<RcVm | null>(() => {
  const s = activeSession.value
  if (!s) return null
  const attempt = activeReconnectAttempt.value
  if (s.state === 'connecting') {
    return {
      phase: 'connecting',
      title: `正在与 ${s.host.user}@${s.host.ip} 建立安全会话…`,
      attempt: 0,
      bar: 'slide',
    }
  }
  if (s.state === 'reconnecting') {
    // retryAt 有值=退避等待；无值=重连请求已发出、等待建连结果
    if (s.retryAt != null) {
      return { phase: 'waiting', title: '连接已断开，正在尝试重新连接', attempt, bar: 'shrink' }
    }
    return { phase: 'trying', title: `正在重新连接（第 ${attempt} 次尝试）…`, attempt, bar: 'slide' }
  }
  if (s.state === 'offline') {
    return {
      phase: 'offline',
      title: '连接已断开',
      reason: s.disconnectReason || '终端输入已冻结，可重新连接',
      attempt,
      bar: 'none',
    }
  }
  return null
})

/** 顶部状态条：连接/等待/尝试/离线终态/成功闪现——全程不遮挡终端，可滚动可复制 */
const bannerOn = computed(() => flashOn.value || !!rc.value)

/** 设置中的最大尝试次数（0=不限），状态条显示"第 N / M 次" */
const rcMaxAttempts = computed(() =>
  Math.max(0, Math.round(savedSettings.autoReconnectMaxAttempts) || 0),
)

/** 当前退避窗口总时长（进度条收缩动画时长） */
const rcDelayMs = computed(() => {
  const n = rc.value?.attempt ?? 0
  return n > 0 ? autoReconnectDelayMs(n) : 0
})

/** 倒计时本地时钟（epoch ms）：仅退避等待期间以 250ms 节拍刷新，避免秒数跳动 */
const nowTs = ref(Date.now())
let nowTimer: ReturnType<typeof setInterval> | null = null
watch(
  () => rc.value?.phase === 'waiting',
  active => {
    if (active && !nowTimer) {
      nowTs.value = Date.now()
      nowTimer = setInterval(() => { nowTs.value = Date.now() }, 250)
    } else if (!active && nowTimer) {
      clearInterval(nowTimer)
      nowTimer = null
    }
  },
  { immediate: true },
)
onUnmounted(() => {
  if (nowTimer) clearInterval(nowTimer)
  if (flashTimer) clearTimeout(flashTimer)
})

/** 距离下次自动重连的整秒数（1s 起） */
const countdownSec = computed(() => {
  const s = activeSession.value
  if (!s?.retryAt) return 0
  return Math.max(0, Math.ceil((s.retryAt - nowTs.value) / 1000))
})

/* ---- 重连成功闪现：reconnecting→online 时顶部绿条停留 1.5s 后自动消失。
   初次 connecting→online 不闪（那本来就是预期内的首连） ---- */
const flashOn = ref(false)
let flashTimer: ReturnType<typeof setTimeout> | null = null
watch(
  () => ({ id: activeSessionId.value, state: activeSession.value?.state ?? null }),
  (cur, prev) => {
    if (!prev || cur.id !== prev.id) return
    if (prev.state === 'reconnecting' && cur.state === 'online') {
      flashOn.value = true
      if (flashTimer) clearTimeout(flashTimer)
      flashTimer = setTimeout(() => { flashOn.value = false }, 1500)
    }
    if (cur.state !== 'online') flashOn.value = false
  },
)

/* ---- 状态条占位：出现/消失后终端可视高度变化，nextTick 重新 fit。
   断线期间 backendId 为空不发 window-change，但最新行列已存入 termSizes，
   重连建连按新尺寸申请 PTY；banner 消失后 fit 回全高再补发 resize ---- */
watch(bannerOn, async () => {
  await nextTick()
  const id = activeSessionId.value
  if (id) safeFit(id)
})

/** 状态条按钮：立即手动重连（退避等待中也可，会接管取消定时器） */
function overlayReconnect() {
  const s = activeSession.value
  if (s) void reconnectBackend(s.id)
}

/** 状态条/卡片按钮：取消连接/取消自动重连（=断开，进入离线冻结态） */
function overlayCancel() {
  const s = activeSession.value
  if (s) void disconnectSession(s.id)
}

/**
 * resetSeq 按 id 对比（不用数组 join——会话顺序变化/关中间标签会错位误清屏）：
 * 仅当同一会话序号真实增长时 reset；新会话首次出现不 reset（终端本就是空的）。
 * watch 在状态变更的 microtask 执行，远早于新 PTY 首帧（至少一个网络 RTT）到达，
 * 不会清掉新连接的 MOTD/提示符输出。
 */
watch(
  () => new Map(sessions.value.map(s => [s.id, s.resetSeq])),
  (cur, prev) => {
    for (const [id, seq] of cur) {
      const old = prev?.get(id)
      if (old !== undefined && old !== seq) {
        const inst = termInsts.get(id)
        inst?.term.reset()
        if (id === activeSessionId.value) inst?.term.focus()
      }
    }
  },
)

/* ---- 工具栏 ---- */
function activeTerm(): Terminal | null {
  const id = activeSessionId.value
  return id ? (termInsts.get(id)?.term ?? null) : null
}

function termScrollTop() {
  activeTerm()?.scrollToTop()
}

function termScrollBottom() {
  activeTerm()?.scrollToBottom()
}

function clearScreen() {
  activeTerm()?.clear()
}

/* ---- 广播命令（一次发送到多个会话） ---- */
const bcastOpen = ref(false)
const bcastCmd = ref('')
const bcastPopOpen = ref(false)
const selectedIds = ref<string[]>([])
const bcastInputEl = ref<HTMLInputElement | null>(null)
const bcastHistory: string[] = []
let bcastHistIdx = 0

/** 可作为广播目标的在线会话 */
const onlineTargets = computed(() => sessions.value.filter(s => s.state === 'online'))

/** 选中且仍然在线的会话（自动过滤已断开/已关闭的选择） */
const effectiveSelected = computed<Session[]>(() =>
  selectedIds.value
    .map(id => sessions.value.find(s => s.id === id))
    .filter((s): s is Session => !!s && s.state === 'online'),
)

const targetLabel = computed(() => {
  const total = onlineTargets.value.length
  const n = effectiveSelected.value.length
  if (!total) return '无在线会话'
  if (n === total) return `全部在线 · ${n}`
  if (n === 0) return '未选择会话'
  return `已选 ${n} / ${total} 台`
})

/* ============================================================
 * 终端内查找（xterm SearchAddon）
 *
 * 唤起：设置里的「查找」快捷键（lib/shortcuts.ts）或命令面板，二者都 bump
 * termFindTick；查找条为浮动层，随活动会话切换重新统计（各会话自带 addon）。
 * ============================================================ */
/** 空态底部的快捷键提示：绑定值来自设置，标签按当前平台渲染 */
const quickHints = computed(() => [
  { label: '新建连接', keys: comboParts(savedSettings['key.newTab']) },
  { label: '新建终端窗口', keys: comboParts(savedSettings['key.newWindow']) },
  { label: '命令面板', keys: comboParts(savedSettings['key.palette']) },
])

const findOpen = ref(false)
const findQuery = ref('')
const findCase = ref(false)
const findWhole = ref(false)
/** 当前命中序号（0 基）与总数；无检索词时为 null */
const findResult = ref<{ index: number; count: number } | null>(null)
const findInputEl = ref<HTMLInputElement | null>(null)

function activeSearch(): SearchAddon | undefined {
  return termInsts.get(activeSessionId.value ?? '')?.search
}

function findOpts() {
  // decorations 仅接受 #RRGGBB（xterm SearchAddon 约束），故用配色方案里的实心色阶：
  // 全部命中淡底、当前命中重底，标尺用方案强调色
  const p = termPalette.value
  return {
    caseSensitive: findCase.value,
    wholeWord: findWhole.value,
    decorations: {
      matchBackground: p.matchBackground,
      activeMatchBackground: p.activeMatchBackground,
      matchOverviewRuler: p.matchRuler,
      activeMatchColorOverviewRuler: p.matchRuler,
    },
  }
}

/** 执行一次检索：dir=1 下一个 / -1 上一个；incremental 用于输入即时高亮 */
function runSearch(dir: 1 | -1, incremental = false) {
  const search = activeSearch()
  if (!search) return
  const q = findQuery.value
  if (!q) {
    findResult.value = null
    search.clearDecorations()
    return
  }
  const opts = { ...findOpts(), incremental }
  if (dir === 1) search.findNext(q, opts)
  else search.findPrevious(q, opts)
}

/** 开关查找条：关闭时清空高亮并交还终端焦点 */
function toggleFind(force?: boolean) {
  if ((force ?? !findOpen.value) === false) {
    closeFind()
    return
  }
  // 无活动会话时无终端可查，明确提示而不是弹出一个空条
  if (!activeSessionId.value) {
    toast('当前没有活动终端会话', 'info', 1600)
    return
  }
  findOpen.value = true
  nextTick(() => findInputEl.value?.select())
}

function closeFind() {
  findOpen.value = false
  findResult.value = null
  activeSearch()?.clearDecorations()
  const id = activeSessionId.value
  if (id) termInsts.get(id)?.term.focus()
}

// 快捷键/命令面板唤起（再次按同一快捷键收起，与常见编辑器一致）
watch(termFindTick, () => toggleFind())

// 输入即增量高亮；勾选条件变化时重跑当前检索词
watch([findQuery, findCase, findWhole], () => runSearch(1, true))

// 切换标签：查找条保留打开状态，但计数按新会话重新算
watch(activeSessionId, () => {
  findResult.value = null
  if (findOpen.value && findQuery.value) runSearch(1)
})

const findCountLabel = computed(() => {
  const r = findResult.value
  if (!findQuery.value || !r) return ''
  return r.count ? `${r.index + 1}/${r.count}` : '无匹配'
})

function toggleBroadcast() {
  if (!bcastOpen.value) {
    if (!onlineTargets.value.length) {
      toast('当前没有可广播的在线会话', 'warn')
      return
    }
    bcastOpen.value = true
    // 打开时若选择已失效（如上次的会话全部关闭），默认全选在线会话
    if (!effectiveSelected.value.length) selectedIds.value = onlineTargets.value.map(s => s.id)
    nextTick(() => bcastInputEl.value?.focus())
  } else {
    bcastOpen.value = false
    bcastPopOpen.value = false
  }
}

/* 广播条开/关都会改变 .term-instance 的 bottom（style.css 中 bcast-on 的避让高度），
   但终端可视区高度变化不会触发 wrapEl 的 ResizeObserver（包裹层尺寸没变），必须手动
   fit：xterm 重算行列 → onResize → window-change → 远端重绘提示符，
   保证 shell 提示符始终露在广播条上方而不被遮挡。 */
watch(bcastOpen, async () => {
  await nextTick()
  const id = activeSessionId.value
  if (id) safeFit(id)
})

function toggleTarget(id: string) {
  const i = selectedIds.value.indexOf(id)
  if (i === -1) selectedIds.value.push(id)
  else selectedIds.value.splice(i, 1)
}

function selectAllOnline() {
  selectedIds.value = onlineTargets.value.map(s => s.id)
}

/** 广播 = 把命令文本 + 回车写入每个目标会话的 PTY，远端 shell 自行执行 */
function broadcastSend() {
  const raw = bcastCmd.value.trim()
  if (!raw) return
  const targets = effectiveSelected.value
  if (!targets.length) {
    toast('请选择至少一个在线会话', 'warn')
    return
  }
  for (const s of targets) sendInput(s.id, raw + '\r')
  if (bcastHistory[0] !== raw) {
    bcastHistory.unshift(raw)
    if (bcastHistory.length > 30) bcastHistory.pop()
  }
  bcastHistIdx = bcastHistory.length
  bcastCmd.value = ''
  toast(`已向 ${targets.length} 个会话广播命令`, 'ok')
}

function onBcastKey(e: KeyboardEvent) {
  e.stopPropagation()
  if (e.key === 'Enter') {
    e.preventDefault()
    broadcastSend()
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    if (bcastHistIdx > 0) {
      bcastHistIdx--
      bcastCmd.value = bcastHistory[bcastHistIdx]
    }
  } else if (e.key === 'ArrowDown') {
    e.preventDefault()
    if (bcastHistIdx < bcastHistory.length - 1) {
      bcastHistIdx++
      bcastCmd.value = bcastHistory[bcastHistIdx]
    } else {
      bcastHistIdx = bcastHistory.length
      bcastCmd.value = ''
    }
  } else if (e.key === 'Escape') {
    e.preventDefault()
    if (bcastPopOpen.value) bcastPopOpen.value = false
    else if (bcastCmd.value) bcastCmd.value = ''
    else bcastOpen.value = false
  }
}

function stateDotCls(state: SessionState) {
  return state === 'online' ? 'st-ok'
    : state === 'connecting' ? 'st-info'
    : state === 'reconnecting' ? 'st-warn'
    : state === 'idle' ? 'st-idle'
    : 'st-err'
}

function stateLabel(state: SessionState) {
  return state === 'online' ? '在线'
    : state === 'connecting' ? '连接中'
    : state === 'reconnecting' ? '重连中'
    : state === 'idle' ? '空闲'
    : '已断开'
}

/* ---- 组件内快捷键：仅保留与组件内部状态强绑定的广播条开关；
   新建/关闭标签、查找、命令面板等设置可绑定的命令统一由 lib/shortcuts.ts 派发 ---- */
function onKey(e: KeyboardEvent) {
  // xterm 聚焦时 e.target 是其内部辅助 textarea，不视为表单输入，快捷键照常生效
  const t = e.target as HTMLElement | null
  const inForm =
    t &&
    (t.tagName === 'INPUT' ||
      t.tagName === 'SELECT' ||
      (t.tagName === 'TEXTAREA' && !t.classList.contains('xterm-helper-textarea')))
  if (inForm) return

  // ⌘/Ctrl+Shift+B：切换广播命令条
  if ((e.metaKey || e.ctrlKey) && e.shiftKey && e.key.toLowerCase() === 'b') {
    e.preventDefault()
    toggleBroadcast()
  }
}

onMounted(() => {
  document.addEventListener('keydown', onKey)
  // 终端可视尺寸变化（Dock 拖拽/窗口缩放）时重新 fit，并按剩余空间
  // 决定悬浮工具条/广播条是否显示（0 高容器中绝对定位子元素会溢出拦截 Dock 按钮）
  resizeObs = new ResizeObserver(() => {
    const h = wrapEl.value?.clientHeight ?? 0
    termSpaceEnough.value = h >= TERM_TOOLS_MIN_HEIGHT
    bcastSpaceEnough.value = h >= BCAST_MIN_HEIGHT
    floatCoexistEnough.value = h >= FLOAT_COEXIST_MIN_HEIGHT
    const id = activeSessionId.value
    if (id) safeFit(id)
  })
  // 先按当前真实高度同步一次：覆盖态冷启动时避免首帧悬浮元素闪现
  const initH = wrapEl.value?.clientHeight ?? 0
  termSpaceEnough.value = initH >= TERM_TOOLS_MIN_HEIGHT
  bcastSpaceEnough.value = initH >= BCAST_MIN_HEIGHT
  floatCoexistEnough.value = initH >= FLOAT_COEXIST_MIN_HEIGHT
  if (wrapEl.value) resizeObs.observe(wrapEl.value)
})
onUnmounted(() => {
  document.removeEventListener('keydown', onKey)
  // 粘贴保护弹窗若开着，一并摘除其 Esc/Enter 接管监听
  window.removeEventListener('keydown', onPasteGuardKey, true)
  resizeObs?.disconnect()
  // 组件重建（HMR 等）时销毁全部 xterm 并注销 sink，
  // 避免旧 sink 闭包持有 detached xterm、数据写入不可见实例
  for (const [id, inst] of termInsts) {
    inst.disposables.forEach(d => d.dispose())
    inst.term.dispose()
    detachTerminal(id)
  }
  termInsts.clear()
  termEls.clear()
})

/* ---- 空态（关闭所有 Tab 后）：最近连接取主机列表前 3 台，在线优先 ---- */
const hasSessions = computed(() => sessions.value.length > 0)

/* ---- 空白终端窗口（新建窗口）：未连接主机时给一层可发现性提示 ---- */
const activeBlank = computed(() => isBlankSession(activeSession.value))

/* ---- 空态「最近的连接」：只列最近连过的主机（按连接时间倒序），
   主机已从列表删除的条目不展示；点击直接建连 ---- */
const recentConnRows = computed(() => {
  const byId = new Map(hosts.value.map(h => [h.id, h]))
  const rows: { host: (typeof hosts.value)[number]; at: number }[] = []
  for (const r of recentConnections.value) {
    const h = byId.get(r.hostId)
    if (h) rows.push({ host: h, at: r.connectedAt })
  }
  return rows.sort((a, b) => b.at - a.at)
})

/** 打开本机终端（系统终端程序，工作目录为用户主目录）：
 *  应用内暂无本地 Shell 会话通道，这里走系统终端——与 SFTP 本地栏「在终端打开」同一条命令 */
async function openLocalTerminal() {
  try {
    await invoke('local_open_terminal', { path: '' })
  } catch (e) {
    toast(`打开本地终端失败：${typeof e === 'string' ? e : (e as Error)?.message ?? e}`, 'err', 2600)
  }
}

/* ---- 快速连接列表（标签栏「+」/⌘⇧T 空白标签内容）：最近连接优先，其余按名称 ---- */
const quickRows = computed(() => {
  const seen = new Set<string>()
  const rows: typeof hosts.value = []
  for (const r of recentConnections.value) {
    const h = hosts.value.find(x => x.id === r.hostId)
    if (h && !seen.has(h.id)) {
      seen.add(h.id)
      rows.push(h)
    }
  }
  const rest = hosts.value
    .filter(h => !seen.has(h.id))
    .sort((a, b) => a.id.localeCompare(b.id, 'zh-CN'))
  return [...rows, ...rest]
})
const quickRecentCount = computed(() => {
  const ids = new Set(hosts.value.map(h => h.id))
  return recentConnections.value.filter(r => ids.has(r.hostId)).length
})

function dotClass(status: HostStatus) {
  return status === 'online' ? 'online' : status === 'offline' ? 'offline' : 'warn'
}
</script>

<template>
  <div
    ref="wrapEl"
    class="terminal-wrap"
    :class="{ 'rc-banner-on': bannerOn && hasSessions }"
    :style="termSurface"
  >
    <!-- 工具栏：广播开启且高度不足以垂直共存时让位隐藏（Esc 关广播后恢复）；
         查找条打开时同样让位，两个浮动条不叠在同一角落 -->
    <div v-show="hasSessions && termSpaceEnough && (!bcastOpen || floatCoexistEnough) && !findOpen"
         class="term-tools" :class="{ pinned: bcastOpen }">
      <button title="滚动到顶部" @click="termScrollTop">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
          <line x1="12" y1="19" x2="12" y2="5"></line>
          <polyline points="5 12 12 5 19 12"></polyline>
        </svg>
      </button>
      <button title="滚动到底部" @click="termScrollBottom">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
          <line x1="12" y1="5" x2="12" y2="19"></line>
          <polyline points="19 12 12 19 5 12"></polyline>
        </svg>
      </button>
      <button title="清屏" @click="clearScreen">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M3 6h18M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2"></path>
          <path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"></path>
        </svg>
      </button>
      <button
        class="bcast-tool"
        :class="{ on: bcastOpen }"
        :title="`广播命令到多个会话 (${fmtCombo('⌘⇧B')})`"
        @click="toggleBroadcast"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <circle cx="5.5" cy="12" r="2.2"></circle>
          <circle cx="18.5" cy="6" r="2.2"></circle>
          <circle cx="18.5" cy="18" r="2.2"></circle>
          <path d="M7.6 10.9 16.4 7.1"></path>
          <path d="M7.6 13.1l8.8 3.8"></path>
        </svg>
      </button>
    </div>

    <!-- 终端内查找条：⌘F / 命令面板唤起；Enter 下一个、Shift+Enter 上一个、Esc 关闭 -->
    <div v-show="findOpen" class="term-find">
      <input
        ref="findInputEl"
        v-model="findQuery"
        class="tf-input"
        type="text"
        placeholder="查找"
        spellcheck="false"
        @keydown.enter.exact.prevent="runSearch(1)"
        @keydown.shift.enter.prevent="runSearch(-1)"
        @keydown.esc.prevent="closeFind()"
      >
      <span class="tf-count">{{ findCountLabel }}</span>
      <button class="tf-toggle" :class="{ on: findCase }" title="区分大小写" @click="findCase = !findCase">Aa</button>
      <button class="tf-toggle" :class="{ on: findWhole }" title="全词匹配" @click="findWhole = !findWhole">全词</button>
      <button title="上一个 (Shift+Enter)" @click="runSearch(-1)">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
          <polyline points="18 15 12 9 6 15"></polyline>
        </svg>
      </button>
      <button title="下一个 (Enter)" @click="runSearch(1)">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
          <polyline points="6 9 12 15 18 9"></polyline>
        </svg>
      </button>
      <button title="关闭 (Esc)" @click="closeFind()">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
          <line x1="18" y1="6" x2="6" y2="18"></line>
          <line x1="6" y1="6" x2="18" y2="18"></line>
        </svg>
      </button>
    </div>
    <!-- 终端：每会话一个 xterm 容器，v-show 保持实例存活 -->
    <div v-show="hasSessions" class="term-stage" :class="{ 'bcast-on': bcastOpen }">
      <!-- 背景图片图层：铺在 .term-stage 的背景色之上、xterm 实例之下（见 style.css） -->
      <div v-if="bgImageOn" class="term-bgimg" aria-hidden="true"></div>
      <div
        v-for="s in terminalSessions"
        :key="s.id"
        v-show="s.id === activeSessionId"
        :ref="el => setTermEl(s.id, el as Element | null)"
        class="term-instance"
      ></div>

      <!-- 快速连接：悬浮于空终端之上的列表面（最近连接优先），选中即原地转正为该主机连接；
           右键菜单/终端区右缘热区仍可达，空态右击走应用菜单 -->
      <div v-if="activeBlank" class="quick-conn">
        <div class="qc-head">
          <span class="qc-title">快速连接</span>
          <button
            v-if="quickRecentCount > 0"
            class="qc-clear"
            title="清空最近连接历史"
            @click="clearRecentConnections"
          >清空</button>
        </div>
        <div class="qc-list">
          <button
            v-for="(h, i) in quickRows"
            :key="h.id"
            class="qc-row"
            :disabled="h.status === 'offline'"
            @click="openSession(h.id)"
          >
            <span class="dot" :class="dotClass(h.status)"></span>
            <span class="qc-name">{{ h.id }}</span>
            <span class="qc-addr mono">{{ h.group || '/' }} · {{ h.user }}@{{ h.ip }}:{{ h.port }}</span>
            <em v-if="i < quickRecentCount" class="qc-recent">最近</em>
          </button>
          <div v-if="quickRows.length === 0" class="qc-empty">还没有已保存的主机</div>
        </div>
      </div>
    </div>

    <!-- ============ 连接/断线/重连/终态：统一用顶部状态条，全程不遮挡快照 ============ -->
    <div
      v-if="bannerOn && hasSessions"
      class="rc-banner"
      :class="flashOn ? 'ok' : rc ? `p-${rc.phase}` : ''"
      role="status"
    >
      <span class="rcb-dot" aria-hidden="true"></span>

      <template v-if="flashOn">
        <span class="rcb-text">连接已恢复 · 会话已重新建立</span>
      </template>
      <template v-else-if="rc">
        <span class="rcb-text">
          <template v-if="rc.phase === 'waiting'">
            连接已断开，正在尝试重新连接 · <b>{{ countdownSec }}</b> 秒后重试
          </template>
          <template v-else>{{ rc.title }}</template>
        </span>

        <!-- offline：原因弱化跟在标题后，空间不足时省略 -->
        <span v-if="rc.phase === 'offline'" class="rcb-reason" :title="rc.reason">{{ rc.reason }}</span>

        <span v-if="rc.phase === 'waiting'" class="rcb-att">
          第 <b>{{ rc.attempt }}</b>{{ rcMaxAttempts > 0 ? ` / ${rcMaxAttempts}` : '' }} 次
        </span>

        <!-- 右侧操作区 -->
        <span class="rcb-actions">
          <template v-if="rc.phase === 'waiting'">
            <button class="rcb-btn primary" @click="overlayReconnect">立即重连</button>
            <button class="rcb-btn ghost" @click="overlayCancel">取消重连</button>
          </template>
          <template v-else-if="rc.phase === 'connecting'">
            <button class="rcb-btn ghost" @click="overlayCancel">取消连接</button>
          </template>
          <template v-else-if="rc.phase === 'offline'">
            <button class="rcb-btn primary" @click="overlayReconnect">重新连接</button>
          </template>
          <template v-else>
            <span class="rcb-spin"></span>
            <span class="rcb-att">建立新会话中…</span>
          </template>
        </span>
      </template>

      <!-- 底边进度线：退避按真实窗口收缩；尝试/连接中不定滑动；离线不显示 -->
      <span v-if="!flashOn && rc?.bar !== 'none'" class="rcb-bar">
        <i
          v-if="rc?.bar === 'shrink'"
          :key="rc.attempt"
          class="shrink"
          :style="{ animationDuration: `${rcDelayMs}ms` }"
        ></i>
        <i v-else class="slide"></i>
      </span>
      <span v-else-if="flashOn" class="rcb-bar"><i class="full"></i></span>
    </div>

    <!-- 广播命令条：一次发送命令到多个会话（空间不足时随 Dock 拖拽自动隐藏） -->
    <div v-if="hasSessions && bcastOpen && bcastSpaceEnough" class="bcast">
      <div v-if="bcastPopOpen" class="bcast-scrim" @click="bcastPopOpen = false"></div>

      <div v-if="bcastPopOpen" class="bcast-pop">
        <div class="bp-head">
          目标会话
          <span>{{ effectiveSelected.length }} / {{ onlineTargets.length }}</span>
        </div>
        <div class="bp-list">
          <button
            v-for="s in sessions"
            :key="s.id"
            class="bp-item"
            :class="{ disabled: s.state !== 'online' }"
            :disabled="s.state !== 'online'"
            @click="toggleTarget(s.id)"
          >
            <span class="bp-check" :class="{ on: selectedIds.includes(s.id) }">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"></polyline></svg>
            </span>
            <span class="dot" :class="stateDotCls(s.state)"></span>
            <span class="bp-name">{{ s.host.id }}</span>
            <span class="bp-addr">{{ s.host.ip ? `${s.host.user}@${s.host.ip}` : '未选择主机' }}</span>
            <span class="bp-state">{{ stateLabel(s.state) }}</span>
          </button>
          <div v-if="!sessions.length" class="bp-empty">暂无可选会话</div>
        </div>
        <div class="bp-foot">
          <button @click="selectAllOnline">全选在线</button>
          <button @click="selectedIds = []">清空</button>
        </div>
      </div>

      <div class="bcast-bar">
        <span class="bcast-ico" title="广播模式">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <circle cx="5.5" cy="12" r="2.2"></circle>
            <circle cx="18.5" cy="6" r="2.2"></circle>
            <circle cx="18.5" cy="18" r="2.2"></circle>
            <path d="M7.6 10.9 16.4 7.1"></path>
            <path d="M7.6 13.1l8.8 3.8"></path>
          </svg>
        </span>

        <button class="bcast-targets" :class="{ none: effectiveSelected.length === 0 }" @click.stop="bcastPopOpen = !bcastPopOpen">
          <span>{{ targetLabel }}</span>
          <svg class="chev" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"></polyline></svg>
        </button>

        <input
          ref="bcastInputEl"
          v-model="bcastCmd"
          class="bcast-input"
          type="text"
          spellcheck="false"
          autocomplete="off"
          placeholder="输入命令，按 Enter 广播到所选会话（↑/↓ 切换历史，Esc 关闭）"
          @keydown="onBcastKey"
        >

        <button
          class="bcast-send"
          :disabled="!bcastCmd.trim() || effectiveSelected.length === 0"
          @click="broadcastSend"
        >
          发送
          <kbd>{{ ENTER_LABEL }}</kbd>
        </button>
      </div>
    </div>

    <!-- 空态（关闭所有 Tab 后） -->
    <div v-if="!hasSessions" class="tp-empty">
      <div class="icon-wrap">
        <div class="icon-box">
          <AppLogo />
        </div>
      </div>
      <h1>没有活动的会话</h1>
      <p>从下面的最近连接里选一台继续，或打开一个新的终端窗口。</p>

      <div class="actions">
        <button class="btn primary" @click="openLocalTerminal">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
            <path d="M7 9.5L9.5 12L7 14.5"/><path d="M13 14.5h4"/>
            <rect x="2.5" y="4" width="19" height="16" rx="3"/>
          </svg>
          本地终端
        </button>
      </div>

      <div v-if="recentConnRows.length" class="recent">
        <div class="recent-label">最近的连接</div>
        <div class="recent-list">
          <button
            v-for="r in recentConnRows" :key="r.host.id" class="recent-item"
            :disabled="r.host.status === 'offline'"
            @click="openSession(r.host.id)"
          >
            <span class="dot" :class="dotClass(r.host.status)"></span>
            <span class="rname">{{ r.host.id }}</span>
            <span class="raddr">{{ r.host.user }}@{{ r.host.ip }}</span>
            <span class="rgo">
              <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
                <path d="M9 6l6 6-6 6"/>
              </svg>
            </span>
          </button>
        </div>
      </div>

      <div class="hints">
        <span v-for="h in quickHints" :key="h.label">
          <kbd v-for="(k, i) in h.keys" :key="i">{{ k }}</kbd> {{ h.label }}
        </span>
      </div>
    </div>

    <!-- 终端右键菜单：复用 SFTP 上下文菜单组件（定位/边界夹取/键盘导航内置） -->
    <ContextMenu v-model:visible="termMenuOpen" :x="termMenuPos.x" :y="termMenuPos.y" :items="termMenuItems" />

    <!-- ============ 粘贴保护确认弹窗 ============ -->
    <div v-if="pasteGuardOpen" class="mask show" @click.self="cancelPasteGuard">
      <div class="modal tp-paste-modal" role="alertdialog" aria-modal="true">
        <div class="modal-head">
          <div class="modal-icon tp-paste-icon">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"></path>
              <path d="M9 12l2 2 4-4"></path>
            </svg>
          </div>
          <div class="modal-title">
            <h2>粘贴保护</h2>
            <p>粘贴前请确认，内容将发送至远端执行</p>
          </div>
        </div>

        <div class="tp-paste-body">
          <div class="tp-paste-label">内容预览（控制字符已转义显示）</div>
          <pre class="tp-paste-preview">{{ pastePreview.join('\n') }}</pre>
        </div>

        <div class="modal-foot">
          <span class="spacer"></span>
          <button type="button" class="btn ghost" @click="cancelPasteGuard">取消（Esc）</button>
          <button type="button" class="btn primary" @click="confirmPasteGuard">确认粘贴（↵）</button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
/* ============================================================
 * 连接/断线/重连状态条（VS Code Remote 范式，色值映射项目设计令牌）
 *
 * 唯一形态：终端最上沿 28px 细状态条，连接中/退避/尝试/离线终态/成功
 * 全程显示。真实占位（term-instance 下移避让），不遮罩、不模糊：
 * 断线快照始终清晰，可滚轮回看、可框选复制，输入仍由 store 冻结。
 * ============================================================ */
.rc-banner{
  position:absolute;top:0;left:0;right:0;z-index:7;
  height:28px;
  display:flex;align-items:center;gap:7px;
  padding:0 8px 0 10px;
  background:var(--panel-2);
  border-bottom:1px solid var(--border);
  overflow:hidden;
  font-size:11px;color:var(--muted);
  animation:rcb-slide .22s cubic-bezier(.16,1,.3,1);
}
@keyframes rcb-slide{from{transform:translateY(-100%)}to{transform:none}}

/* 状态点 */
.rcb-dot{
  position:relative;
  flex:none;width:7px;height:7px;border-radius:50%;
  background:var(--orange);
  box-shadow:0 0 0 2px rgba(255,158,100,.15);
  animation:rcb-pulse 1.6s ease-in-out infinite;
}
@keyframes rcb-pulse{
  0%,100%{box-shadow:0 0 0 2px rgba(255,158,100,.15)}
  50%{box-shadow:0 0 0 5px rgba(255,158,100,0)}
}
.p-connecting .rcb-dot{
  background:var(--blue);
  animation:rcb-pulse-blue 1.6s ease-in-out infinite;
}
@keyframes rcb-pulse-blue{
  0%,100%{box-shadow:0 0 0 2px rgba(122,162,247,.15)}
  50%{box-shadow:0 0 0 5px rgba(122,162,247,0)}
}
/* 连接中：状态点外扩一圈涟漪（transform/opacity，不触发布局） */
.p-connecting .rcb-dot::after{
  content:'';position:absolute;inset:-3px;border-radius:50%;
  border:1px solid rgba(122,162,247,.55);
  animation:rcb-ring 1.4s ease-out infinite;
  pointer-events:none;
}
@keyframes rcb-ring{
  0%{transform:scale(.6);opacity:.9}
  100%{transform:scale(2.2);opacity:0}
}
/* 连接中：整条状态条上的柔光横扫，指示「握手进行中」 */
.rc-banner.p-connecting::after{
  content:'';position:absolute;top:0;bottom:0;left:0;width:26%;
  background:linear-gradient(90deg,transparent,rgba(122,162,247,.14),transparent);
  animation:rcb-sheen 1.8s ease-in-out infinite;
  pointer-events:none;
}
@keyframes rcb-sheen{
  from{transform:translateX(-100%)}
  to{transform:translateX(400%)}
}
/* 离线终态：红色常亮，不再脉冲（自动流程已停止） */
.p-offline .rcb-dot{
  background:var(--red);
  box-shadow:0 0 0 2px rgba(247,118,142,.14);
  animation:none;
}
.rc-banner.ok .rcb-dot{
  background:var(--green);
  box-shadow:0 0 0 2px rgba(61,220,132,.15);
  animation:none;
}

.rcb-text{flex:none;white-space:nowrap}
.rcb-text b{color:var(--text);font-weight:600;font-variant-numeric:tabular-nums}
/* offline 原因：吃掉剩余空间，过长省略；title 悬停看全量 */
.rcb-reason{
  flex:1;min-width:0;
  color:var(--muted-2);font-size:10.5px;
  white-space:nowrap;overflow:hidden;text-overflow:ellipsis;
}
.p-offline .rcb-text{color:var(--red)}
.rcb-att{
  flex:none;font-size:10.5px;color:var(--muted-2);white-space:nowrap;
}
.rcb-att b{color:var(--muted);font-weight:600;font-variant-numeric:tabular-nums}
.rc-banner.ok .rcb-text{color:var(--green)}

/* 右侧操作区 */
.rcb-actions{
  margin-left:auto;flex:none;
  display:flex;align-items:center;gap:7px;
}
.rcb-btn{
  height:20px;padding:0 9px;
  border-radius:5px;font:inherit;font-size:10.5px;font-weight:600;
  cursor:pointer;white-space:nowrap;
  transition:background .15s,border-color .15s,box-shadow .15s;
}
.rcb-btn.primary{
  background:linear-gradient(180deg,rgba(61,220,132,.17),rgba(61,220,132,.07));
  border:1px solid rgba(61,220,132,.32);
  color:var(--green);
}
.rcb-btn.primary:hover{
  background:linear-gradient(180deg,rgba(61,220,132,.26),rgba(61,220,132,.11));
  border-color:rgba(61,220,132,.52);
  box-shadow:0 0 12px rgba(61,220,132,.12);
}
.rcb-btn.ghost{
  background:transparent;border:1px solid var(--border);color:var(--muted);
}
.rcb-btn.ghost:hover{background:var(--hover);color:var(--text)}
.rcb-spin{
  width:10px;height:10px;border-radius:50%;
  border:2px solid rgba(255,158,100,.25);
  border-top-color:var(--orange);
  animation:rcb-rot .7s linear infinite;
}
.p-connecting .rcb-spin{
  border-color:rgba(122,162,247,.25);border-top-color:var(--blue);
}
@keyframes rcb-rot{to{transform:rotate(360deg)}}

/* 底边进度线：贴状态条下沿 2px（offline 无此元素） */
.rcb-bar{
  position:absolute;left:0;right:0;bottom:0;height:2px;
  background:var(--border-soft);overflow:hidden;pointer-events:none;
}
.rcb-bar i{display:block;height:100%}
/* 退避倒计时：满→空线性收缩，时长=真实退避窗口（内联 animationDuration） */
.rcb-bar .shrink{
  width:100%;
  background:linear-gradient(90deg,var(--orange),var(--yellow));
  transform-origin:left center;
  animation-name:rcb-shrink;animation-timing-function:linear;animation-fill-mode:forwards;
}
@keyframes rcb-shrink{from{transform:scaleX(1)}to{transform:scaleX(0)}}
/* 尝试/连接中：不定宽条左右滑动（transform 动画，避免逐帧布局） */
.rcb-bar .slide{
  position:absolute;top:0;left:0;height:100%;width:34%;
  background:linear-gradient(90deg,transparent,var(--orange),transparent);
  animation:rcb-scan 1.1s ease-in-out infinite;
}
.p-connecting .rcb-bar .slide{
  background:linear-gradient(90deg,transparent,var(--blue),transparent);
}
@keyframes rcb-scan{
  from{transform:translateX(-100%)}
  to{transform:translateX(300%)}
}
.rcb-bar .full{width:100%;background:var(--green)}

@media (prefers-reduced-motion: reduce){
  .p-connecting .rcb-dot::after,
  .rc-banner.p-connecting::after,
  .rcb-bar .slide{animation:none}
  .rcb-bar .shrink{animation-timing-function:steps(1,end)}
}

/* 状态条真实占位：xterm 容器与悬浮工具栏下移避让（特异性高于全局规则）；
   banner 出现/消失后由 watch(bannerOn) 触发 safeFit 重算行列 */
.rc-banner-on .term-instance{top:32px}
.rc-banner-on .term-tools{top:36px}
.rc-banner-on .term-find{top:36px}

/* 终端内查找条：与 .term-tools 同一浮动语言，占同一角落（工具栏此时让位）。
   底色取 --menu-bg（深浅两套已定义），信息层不参与玻璃透明，保证可读 */
.term-find{
    position:absolute;top:12px;right:18px;z-index:12;
    display:flex;align-items:center;gap:4px;
    padding:4px 6px;
    background:var(--menu-bg);
    border:1px solid var(--border);border-radius:8px;
    box-shadow:0 12px 26px color-mix(in srgb, var(--shadow-color) 45%);
    backdrop-filter:blur(10px);
}
.tf-input{
    width:180px;height:24px;
    padding:0 6px;
    background:transparent;border:none;outline:none;
    color:var(--text);font-family:var(--mono);font-size:12px;
}
.tf-input::placeholder{color:var(--muted-2)}
.tf-count{
    min-width:44px;
    font-size:11px;color:var(--muted);text-align:right;
}
.term-find button{
    height:24px;min-width:24px;padding:0 4px;
    display:flex;align-items:center;justify-content:center;
    background:transparent;border:none;border-radius:6px;
    color:var(--muted);cursor:pointer;
}
.term-find button:hover{background:var(--hover);color:var(--text)}
.term-find button svg{width:14px;height:14px}
.tf-toggle{
    font-size:11px;font-family:var(--mono);
}
.tf-toggle.on{color:var(--accent);background:var(--hover)}

/* 粘贴保护弹窗：复用全局 .mask/.modal/.btn，仅补本组件专属尺寸与预览样式。
   height:auto 覆盖全局 .modal 的固定 640px——本弹窗内容自适应，避免大片空白；
   head/body/foot 间距统一压缩，区域间不留大空隙 */
.tp-paste-modal{width:440px;max-width:calc(100vw - 48px);height:auto}
.tp-paste-modal .modal-head{padding:12px 18px}
.tp-paste-modal .modal-foot{padding:10px 18px}
.tp-paste-icon{color:#f0883e}
.tp-paste-body{padding:10px 18px 12px}
.tp-paste-label{font-size:12px;color:var(--muted);margin-bottom:6px}
.tp-paste-preview{
  margin:0;max-height:200px;overflow:auto;white-space:pre-wrap;word-break:break-all;
  background:var(--veil);border:1px solid var(--border);
  border-radius:8px;padding:10px 12px;font-size:12px;line-height:1.55;
  font-family:'JetBrains Mono','SF Mono',Menlo,Consolas,monospace;color:var(--text);
}

/* 快速连接：空白标签的完整列表面（FinalShell 新标签页同款），最近连接优先 */
.quick-conn{
  position:absolute;inset:0;z-index:2;display:flex;flex-direction:column;
  background:var(--term-surface, var(--term-bg));
  overflow:auto;
}
.quick-conn .qc-head{
  display:flex;align-items:center;gap:10px;
  padding:12px 16px 8px;flex-shrink:0;
}
.quick-conn .qc-title{font-size:13px;font-weight:600;color:var(--text-strong);letter-spacing:.04em}
.quick-conn .qc-clear{
  margin-left:auto;padding:3px 12px;border-radius:5px;
  border:1px solid var(--border);background:transparent;
  color:var(--muted);font-size:11px;cursor:pointer;transition:.12s;
}
.quick-conn .qc-clear:hover{color:var(--red);border-color:var(--red)}
.quick-conn .qc-list{flex:1;min-height:0;overflow-y:auto;padding:0 8px 14px}
.quick-conn .qc-row{
  display:flex;align-items:center;gap:10px;width:100%;
  padding:6px 10px;border:none;background:transparent;border-radius:6px;
  color:var(--text);cursor:pointer;text-align:left;transition:background .12s;
}
.quick-conn .qc-row:hover:not(:disabled){background:rgba(var(--accent-rgb),.1)}
.quick-conn .qc-row:disabled{color:var(--muted);cursor:default;opacity:.55}
.quick-conn .qc-name{
  flex:0 0 auto;min-width:0;font-size:12.5px;white-space:nowrap;
  overflow:hidden;text-overflow:ellipsis;
}
.quick-conn .qc-addr{
  flex:1 1 auto;min-width:0;font-family:var(--mono);font-size:11px;
  color:var(--muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;
}
.quick-conn .qc-recent{
  flex:0 0 auto;font-style:normal;font-size:10px;
  padding:1px 6px;border-radius:8px;
  background:rgba(var(--accent-rgb),.14);color:var(--green);
}
.quick-conn .qc-empty{padding:22px;text-align:center;font-size:12px;color:var(--muted)}
</style>
