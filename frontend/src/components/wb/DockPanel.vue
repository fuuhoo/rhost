<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { invoke, Channel } from '@tauri-apps/api/core'
import { tempDir } from '@tauri-apps/api/path'
import { open } from '@tauri-apps/plugin-dialog'
import { revealItemInDir } from '@tauri-apps/plugin-opener'
import { activeHost, activeSession, activeSftpCwd, closeDock, connected, dockCollapsed, dockHeight, DOCK_DEFAULT_HEIGHT, dockTab, dockVisible, isDesktopSession, searchTick, sessions, sftpLocalRatio, sftpTreeWidth, sftpViewMode } from '../../stores/session'
import { persistSettings, savedSettings } from '../../stores/settings'
import { toast } from '../../composables/useToast'
import { confirmDialog, confirmState } from '../../composables/useConfirm'
import TunnelPane from './TunnelPane.vue'
import JumpRoutesPanel from './JumpRoutesPanel.vue'
import FileIcon from './FileIcon.vue'
import PermModal from './PermModal.vue'
import { detectPlatform, isTauri } from '../../lib/tauri'
import { errText } from '../../lib/errText'
import { invokeSftpWrite, withSudoRetry, isSudoRequired } from '../../lib/sftpSudo'
import { fmtCombo } from '../../lib/keyHint'
import { dropToCss, watchFileDrop } from '../../lib/fileDrop'
import { getSnapshot, onConfigLoad, patchUiState } from '../../stores/appConfig'
import ContextMenu from './ContextMenu.vue'
import type { MenuItem } from './ContextMenu.vue'
import {
  logs, subscribe as subscribeAppLogs, clear as clearAppLogs, revealLogDir,
  report as reportLog,
  SFTP_TRANSFER_ENQUEUE, SFTP_TRANSFER_START, SFTP_TRANSFER_COMPLETE,
  SFTP_TRANSFER_FAILED, SFTP_TRANSFER_CANCEL, SFTP_TRANSFER_PAUSE,
  SFTP_TRANSFER_RESUME, SFTP_TRANSFER_BLOCKED, SFTP_TRANSFER_RETRY, SFTP_MANAGE_REMOVE,
  SFTP_DROP_ACCEPTED, SFTP_DROP_MISSED,
  SFTP_MANAGE_CHMOD,
  SFTP_MANAGE_RENAME,
  SFTP_EDIT_OPEN, SFTP_EDIT_SYNC, SFTP_EDIT_CONFLICT,
} from '../../stores/applog'
import type { LogLevel } from '../../stores/applog'
import {
  markTransferRunning, runningOnBackend, runningTotal, clearTransferRunning,
} from '../../lib/transferLedger'

type Side = 'local' | 'remote'

/* ---- SFTP 文件系统（本地/远程均为后端真实数据） ---- */
interface FsEntry {
  name: string
  type: 'dir' | 'file'
  size: number
  mtime: string
  perm: string      // e.g. "rwxr-xr-x"
  ownerUser: string // e.g. "root"
  ownerGroup: string// e.g. "root"
  kind: string      // ls -l 类型位：d/l/-/c/b/p/s，空串=后端未给出
  isSymlink: boolean
}

/* 后端 list_local_dir / sftp_list_dir 返回结构（camelCase，两侧同构） */
interface DirListing {
  path: string
  entries: Array<{
    name: string
    isDir: boolean
    isSymlink: boolean
    size: number
    mtime: string
    perm: string
    ownerUser: string
    ownerGroup: string
    kind: string
  }>
}

type SortKey = 'name' | 'size' | 'mtime'
interface SortState { key: SortKey; dir: 1 | -1 }

const localPath = ref('/')
const remotePath = ref('/')
/** 本机主目录（首次 list_local_dir 回填）：仅用于把下载目录显示成 ~ 短形式 */
const localHome = ref('')
/** 本机文件栏开关（设置 → SFTP → 显示本机文件栏）。默认关闭：SFTP 只留远端一栏，
 *  上传走文件区拖拽，下载目录由顶栏「下载到」选择；localPath 始终是可改的下载目标，
 *  首次进入按设置 sftpDownloadDir 解析，留空默认落到系统下载目录下的 rhost */
const showLocalPane = computed(() => savedSettings.sftpShowLocalPane)

/** 后端 resolve_download_dir 返回：path 已展开 ~ 并确保目录存在，home 用于显示 ~ 短形式 */
interface DownloadDirInfo { path: string; home: string }
let downloadDirSyncSeq = 0

/** 解析下载目录（配置为空 → 系统下载目录/rhost）；失败给出提示并返回 null */
async function resolveDownloadDir(configured?: string): Promise<DownloadDirInfo | null> {
  if (!isTauri) return null
  const raw = (configured !== undefined ? configured : savedSettings.sftpDownloadDir ?? '').trim()
  try {
    return await invoke<DownloadDirInfo>('resolve_download_dir', { configured: raw || null })
  } catch (e) {
    toast(String(e), 'warn', 2800)
    return null
  }
}

/** 把本地栏/下载落点同步到设置里的下载目录（启动、设置保存/重置后调用） */
async function syncDownloadDirToSetting() {
  if (!isTauri) return
  const seq = ++downloadDirSyncSeq
  const info = await resolveDownloadDir()
  if (!info || seq !== downloadDirSyncSeq) return
  if (info.home) localHome.value = info.home
  if (normPath(localPath.value) === normPath(info.path)) return
  await loadLocal(info.path)
}

// 设置面板保存/恢复默认、导入配置后，下载目录可能变化：重新解析并切换落点
watch(() => savedSettings.sftpDownloadDir, () => { void syncDownloadDirToSetting() })

/* ---- 行内编辑（新建文件夹/新建文件/重命名统一一个状态，不弹窗） ---- */
type EditKind = 'mkdir' | 'mkfile' | 'rename'
interface EditState { side: Side; kind: EditKind; origName?: string }
const edit = ref<EditState | null>(null)
const editName = ref('')
const editInput = ref<HTMLInputElement | HTMLInputElement[] | null>(null)

/** 重命名输入框位于 v-for 内，Vue 会把模板 ref 收成数组；统一取首个可用元素 */
function focusEditInput(input: HTMLInputElement | HTMLInputElement[] | null, select: boolean) {
  const el = Array.isArray(input) ? input[0] : input
  if (!el) return
  el.focus()
  if (select) el.select()
}

/** 开始编辑：新建类名空；重命名回填原名并全选 */
function startEdit(side: Side, kind: EditKind, target?: FsEntry) {
  if (kind === 'rename' && target) {
    edit.value = { side, kind, origName: target.name }
    editName.value = target.name
  } else {
    edit.value = { side, kind }
    editName.value = ''
  }
  nextTick(() => {
    focusEditInput(editInput.value, kind === 'rename')
  })
}

/** 确认编辑：校验名称/重名 → 调后端 → 刷新；空名/未改名直接收起 */
async function confirmEdit() {
  const st = edit.value
  if (!st) return
  const name = editName.value.trim()
  edit.value = null
  if (!name) return
  if (st.kind === 'rename' && name === st.origName) return
  if (name.includes('/')) {
    toast('名称不能包含 /', 'warn')
    return
  }
  if (name === '.' || name === '..') {
    toast('名称不能为 . 或 ..', 'warn')
    return
  }
  if (st.kind !== 'rename' && entryExists(st.side, name)) {
    toast('已存在同名项', 'warn')
    return
  }
  const base = sidePath(st.side)
  try {
    if (st.kind === 'rename') {
      const oldPath = joinPath(base, st.origName!)
      const newPath = joinPath(base, name)
      await invokeSide(st.side, 'rename', { oldPath, newPath })
    } else if (st.kind === 'mkdir') {
      await invokeSide(st.side, 'mkdir', { path: joinPath(base, name) })
    } else {
      await invokeSide(st.side, 'create_file', { path: joinPath(base, name) })
    }
    void refreshSide(st.side)
  } catch (e) {
    const verb = st.kind === 'rename' ? '重命名' : st.kind === 'mkdir' ? '新建文件夹' : '新建文件'
    const msg = errText(e)
    toast(`${verb}失败：${msg}`, msg.includes('已取消') ? 'info' : 'warn', 4200)
  }
}

/** Esc 取消（edit 先置空，随后的 blur 即 no-op） */
function cancelEdit() {
  edit.value = null
}

/* ---- 文件剪贴板（复制/剪切；记录复制瞬间的源目录绝对路径与元数据，允许随后导航） ---- */
const clipboard = ref<{
  srcSide: Side
  base: string
  mode: 'copy' | 'cut'
  items: { name: string; isDir: boolean; size: number }[]
} | null>(null)

/* ---- 右键菜单状态：事件入口一次性写全坐标与目标，菜单项由 computed 生成 ---- */
const menu = ref<{ x: number; y: number; side: Side; targets: FsEntry[] } | null>(null)

/* 最后交互的一侧：快捷键作用域（点击/右键/导航时更新） */
const lastSide = ref<Side>('local')

const localSelected = ref<Set<string>>(new Set())
const remoteSelected = ref<Set<string>>(new Set())
const localSort = ref<SortState>({ key: 'name', dir: 1 })
const remoteSort = ref<SortState>({ key: 'name', dir: 1 })

/* 本地目录真实数据：由后端 list_local_dir 加载；localPath 始终对应已加载成功的目录 */
const localRaw = ref<FsEntry[]>([])
const localLoading = ref(false)

async function loadLocal(path?: string) {
  if (!isTauri) return // 浏览器 dev 模式无本地 FS，保持空列表
  localLoading.value = true
  try {
    const res = await invoke<DirListing>('list_local_dir', { path: path ?? null })
    localRaw.value = res.entries.map(toFsEntry)
    localPath.value = res.path
    if (!localHome.value) localHome.value = res.path
    localSelected.value = new Set()
  } catch (e) {
    toast(String(e), 'warn', 2200)
  } finally {
    localLoading.value = false
  }
}

/* 远端目录真实数据：由后端 sftp_list_dir 经会话 SFTP 子系统加载。
   remotePath 始终对应已加载成功的目录；请求失败时停留在原目录。 */
const remoteRaw = ref<FsEntry[]>([])
const remoteLoading = ref(false)
let remoteReqSeq = 0 // 竞态守卫：快速切目录/切会话时丢弃过期响应

async function loadRemote(path?: string) {
  const backendId = activeSession.value?.backendId
  if (!isTauri || !backendId) return // 浏览器 dev 模式 / 未连接：保持空列表
  // 远程桌面（VNC / RDP）会话没有 SFTP 通道：调过去只会得到「会话不存在」
  if (activeSession.value && isDesktopSession(activeSession.value)) return
  const req = ++remoteReqSeq
  remoteLoading.value = true
  try {
    const res = await invoke<DirListing>('sftp_list_dir', {
      sessionId: backendId,
      path: path ?? null,
    })
    // 过期响应（用户已继续导航或切换/断开会话）直接丢弃，避免覆盖新视图
    if (req !== remoteReqSeq || activeSession.value?.backendId !== backendId) return
    remoteRaw.value = res.entries.map(toFsEntry)
    remotePath.value = res.path
    remoteSelected.value = new Set()
    // 同一份列表顺手喂给目录树：这一层刚列过，不必再发一次 SFTP 请求
    treeChildren.value[res.path] = treeKidsOf(remoteRaw.value, res.path)
    treeFailed.value[res.path] = false
    pushRemoteHistory(res.path)
  } catch (e) {
    if (req !== remoteReqSeq) return
    toast(String(e), 'warn', 2600)
  } finally {
    if (req === remoteReqSeq) remoteLoading.value = false
  }
}

/** 后端目录项 → 前端通用 FsEntry（本地/远程共用） */
function toFsEntry(e: DirListing['entries'][number]): FsEntry {
  return {
    name: e.name,
    type: e.isDir ? 'dir' : 'file',
    size: e.size,
    mtime: e.mtime,
    perm: e.perm,
    ownerUser: e.ownerUser,
    ownerGroup: e.ownerGroup,
    kind: e.kind,
    isSymlink: e.isSymlink,
  }
}

/** 「类型」列文案：以后端给出的 ls -l 类型位为准，缺失时按 isDir 兜底
 *  （部分 sshd 的 NAME 响应不带 longname，或格式非标准） */
const KIND_LABEL: Record<string, string> = {
  d: '文件夹', l: '链接', c: '字符设备', b: '块设备', p: '管道', s: '套接字', '-': '文件',
}
function kindLabel(e: FsEntry): string {
  const v = KIND_LABEL[e.kind]
  if (v) return v
  return e.type === 'dir' ? '文件夹' : '文件'
}

function joinPath(dir: string, name: string) {
  if (dir === '/') return '/' + name
  return dir + '/' + name
}
function parentPath(path: string) {
  if (path === '/') return '/'
  const i = path.lastIndexOf('/')
  if (i === 0) return '/'
  return path.slice(0, i)
}

/* ---- 远程目录树（「文件」页左栏，FinalShell 形态） ----
   懒加载：只列展开过的目录，且只留目录项；每个目录的子项来源有两条——点三角
   或经过文件列表导航，后者直接复用已经拉到的那份列表，不再多发一次 SFTP 请求。
   状态是 path 作键的几张表，渲染前 DFS 压平成可见行，因此不需要递归组件。 */
interface TreeDir { name: string; path: string }
interface TreeRow extends TreeDir { depth: number; expanded: boolean; loading: boolean; failed: boolean }

const TREE_ROOT = '/'
/** path → 该目录下的子目录（undefined = 还没列过） */
const treeChildren = ref<Record<string, TreeDir[]>>({})
const treeExpanded = ref<Record<string, boolean>>({})
const treeLoading = ref<Record<string, boolean>>({})
const treeFailed = ref<Record<string, boolean>>({})

/** 目录列表 → 树的子节点：与文件列表同一套隐藏规则，避免树里点得到的目录列表里没有 */
function treeKidsOf(list: FsEntry[], dir: string): TreeDir[] {
  return visibleEntries(list)
    .filter(e => e.type === 'dir')
    .map(e => ({ name: e.name, path: joinPath(dir, e.name) }))
    .sort((a, b) => a.name.localeCompare(b.name))
}

async function loadTreeChildren(path: string) {
  const backendId = activeSession.value?.backendId
  if (!isTauri || !backendId) return
  // 远程桌面（VNC / RDP）会话没有 SFTP 通道：请求只会得到「会话不存在」
  if (activeSession.value && isDesktopSession(activeSession.value)) return
  if (treeChildren.value[path] !== undefined || treeLoading.value[path]) return
  treeLoading.value[path] = true
  treeFailed.value[path] = false
  try {
    const res = await invoke<DirListing>('sftp_list_dir', { sessionId: backendId, path })
    if (activeSession.value?.backendId !== backendId) return // 换会话/断开：丢弃过期响应
    treeChildren.value[res.path] = treeKidsOf(res.entries.map(toFsEntry), res.path)
  } catch {
    // 无权限/已删除：留一个可重试的失败标记，不写 children，下次点击会再试
    treeFailed.value[path] = true
  } finally {
    treeLoading.value[path] = false
  }
}

function toggleTree(path: string) {
  if (treeExpanded.value[path]) {
    treeExpanded.value[path] = false
    return
  }
  treeExpanded.value[path] = true
  void loadTreeChildren(path)
}

/** 点行：右侧列表切到该目录，同时展开它，使树与列表停在同一处 */
function onTreeRowClick(r: TreeRow) {
  // 刚拖完的那次 click 不当作导航（拖动路径由 mouseup 单独处理）
  if (performance.now() - lastDragEnd < 350) return
  if (!r.expanded) toggleTree(r.path)
  if (r.path !== remotePath.value) gotoCrumb('remote', r.path)
}

const treeRows = computed<TreeRow[]>(() => {
  const out: TreeRow[] = []
  const walk = (node: TreeDir, depth: number) => {
    const expanded = !!treeExpanded.value[node.path]
    out.push({
      ...node, depth, expanded,
      loading: !!treeLoading.value[node.path],
      failed: !!treeFailed.value[node.path],
    })
    if (!expanded) return
    treeChildren.value[node.path]?.forEach(k => walk(k, depth + 1))
  }
  // 根永远是一行：未列出时它也是可点的重试入口
  walk({ name: TREE_ROOT, path: TREE_ROOT }, 0)
  return out
})

/** 会话建立/切换：清掉上一台主机的树，重新列根目录
    （ssh:// 外部连接不列目录：那会另开一条 SFTP 通道，后端也会拒绝） */
function resetTree() {
  treeChildren.value = {}
  treeExpanded.value = {}
  treeLoading.value = {}
  treeFailed.value = {}
  revealSeq++
  remoteHistory.value = []
  historyOpen.value = false
  if (!activeSession.value?.backendId || extTerminal.value) return
  treeExpanded.value[TREE_ROOT] = true
  void loadTreeChildren(TREE_ROOT)
}

/** 文件列表换目录后把树上那条路径摊开；seq 守卫避免连续 cd 时交错 */
let revealSeq = 0
async function revealInTree(path: string) {
  const chain: string[] = [TREE_ROOT]
  if (path !== TREE_ROOT) {
    let acc = ''
    for (const seg of path.split('/').filter(Boolean)) {
      acc += '/' + seg
      chain.push(acc)
    }
  }
  const my = ++revealSeq
  for (const p of chain) {
    treeExpanded.value[p] = true
    await loadTreeChildren(p)
    if (my !== revealSeq) return // 期间又导航了一次，让最新的那次接管
  }
}

/** 树工具条的刷新：清掉缓存，把仍处于展开状态的层重新列一遍（折叠的不发请求） */
function reloadTree() {
  if (!activeSession.value?.backendId) return
  const open = Object.keys(treeChildren.value).filter(p => treeExpanded.value[p])
  treeChildren.value = {}
  treeFailed.value = {}
  void loadTreeChildren(TREE_ROOT)
  for (const p of open) if (p !== TREE_ROOT) void loadTreeChildren(p)
}

/* ---- 顶栏路径条与目录历史 ---- */
/** 输入框里的路径：随成功加载的目录回写，输入非法路径失败后不会留在屏上 */
const pathDraft = ref(remotePath.value)
const historyOpen = ref(false)
const remoteHistory = ref<string[]>([])

function pushRemoteHistory(p: string) {
  const i = remoteHistory.value.indexOf(p)
  if (i >= 0) remoteHistory.value.splice(i, 1)
  remoteHistory.value.unshift(p)
  if (remoteHistory.value.length > 30) remoteHistory.value.length = 30
}

async function commitPath() {
  const p = pathDraft.value.trim().replace(/\/+$/, '') || '/'
  if (!p.startsWith('/')) {
    toast('请输入以 / 开头的绝对路径', 'warn', 2200)
    pathDraft.value = remotePath.value
    return
  }
  if (p === remotePath.value) { pathDraft.value = p; return }
  await loadRemote(p)
  pathDraft.value = remotePath.value // 失败时 loadRemote 保持原目录，输入框跟着回正
  // 只有真到位了才带着终端一起 cd：失败时不该把终端也带偏
  if (pathDraft.value === p) syncShellCwd(p)
}

function pickHistory(p: string) {
  historyOpen.value = false
  if (p !== remotePath.value) gotoCrumb('remote', p)
}

/** 历史下拉外点击 / Esc 收起：与传输记录浮层同一套 capture 监听，
 *  不用透明遮罩（遮罩会挡住文件区的拖拽上传命中） */
function onHistoryDismiss(e: MouseEvent | KeyboardEvent) {
  if (e.type === 'keydown') {
    if ((e as KeyboardEvent).key !== 'Escape') return
    historyOpen.value = false
    return
  }
  const el = e.target as HTMLElement | null
  if (!el) return
  if (el.closest('.tool-menu')) return
  historyOpen.value = false
}

watch(historyOpen, on => {
  if (on) {
    document.addEventListener('mousedown', onHistoryDismiss, true)
    document.addEventListener('keydown', onHistoryDismiss, true)
  } else {
    document.removeEventListener('mousedown', onHistoryDismiss, true)
    document.removeEventListener('keydown', onHistoryDismiss, true)
  }
})

/** 顶栏「上传」：本机栏可见且已选文件时走本机栏的选择集，否则用系统文件面板选文件 */
function onUploadOrPicker() {
  if (showLocalPane.value && localSel.value.length) { onUpload(); return }
  void uploadViaPicker()
}

/** 顶栏「上传」：本机栏默认隐藏，这里用系统文件面板选文件后直接落到当前远端目录 */
async function uploadViaPicker() {
  if (!connected.value) { toast('请先建立 SSH 连接', 'warn'); return }
  if (!isTauri) { toast('浏览器模式下无法选择本机文件', 'warn'); return }
  try {
    const picked = await open({ multiple: true, title: '选择要上传的文件', defaultPath: localHome.value || undefined })
    const list = typeof picked === 'string' ? [picked] : Array.isArray(picked) ? picked : []
    if (!list.length) return
    await uploadLocalPaths(list)
  } catch (e) {
    toast(String(e), 'warn', 2400)
  }
}

/* ---- 目录树宽度拖拽（持久化在 store.sftpTreeWidth） ---- */
const TREE_MIN_W = 132
const TREE_MAX_W = 420
const isTreeSplitting = ref(false)
let treeSplitting = false
let treeStartX = 0
let treeStartW = 0
let treePendingX = 0
let treeRaf = 0

function startTreeDrag(e: MouseEvent) {
  e.preventDefault()
  treeSplitting = true
  isTreeSplitting.value = true
  treeStartX = e.clientX
  treePendingX = e.clientX
  treeStartW = sftpTreeWidth.value
  document.body.style.userSelect = 'none'
  document.body.style.cursor = 'col-resize'
}

function applyTreeDrag() {
  treeRaf = 0
  sftpTreeWidth.value = Math.min(TREE_MAX_W, Math.max(TREE_MIN_W, treeStartW + treePendingX - treeStartX))
}

function endTreeDrag() {
  treeSplitting = false
  isTreeSplitting.value = false
  if (treeRaf) { cancelAnimationFrame(treeRaf); treeRaf = 0 }
  if (!dragging) {
    document.body.style.userSelect = ''
    document.body.style.cursor = ''
  }
}

/** 双击分割线恢复默认宽度 */
function onTreeDblClick(e: MouseEvent) {
  e.preventDefault()
  sftpTreeWidth.value = 200
}

/* ---- 按侧（local/remote）统一访问路径/原始列表/选择集/刷新 ---- */
function sidePath(side: Side) { return side === 'local' ? localPath.value : remotePath.value }
function sideRaw(side: Side) { return side === 'local' ? localRaw : remoteRaw }
function sideSel(side: Side) { return side === 'local' ? localSelected : remoteSelected }
function refreshSide(side: Side) {
  return side === 'local' ? loadLocal(localPath.value) : loadRemote(remotePath.value)
}
function entryExists(side: Side, name: string) {
  return sideRaw(side).value.some(e => e.name === name)
}

/**
 * 在目标侧为重名项分配一个不存在的候选名：
 *   a.txt → a (1).txt → a (2).txt；a.tar.gz → a.tar (1).gz
 *   无扩展名或纯点开头（.bashrc）→ name (1)
 * `used` 为本批粘贴已占用的名字（尚未落盘，列表里查不到）。
 */
function nextFreeName(side: Side, name: string, used: Set<string>) {
  // 当前目录已有项 + 本批已占用名，一起交给 freeNameIn 取名
  const taken = new Set(used)
  for (const e of sideRaw(side).value) taken.add(e.name)
  return freeNameIn(taken, name)
}

/**
 * 统一派发按侧区分的后端命令：远程命令自动带 sessionId。
 * kind → 本地/远程命令名：
 *   mkdir       mkdir / sftp_mkdir
 *   create_file local_create_file / sftp_create_file
 *   rename      local_rename / sftp_rename
 *   remove      local_remove / sftp_remove
 *   copy        local_copy / sftp_copy
 */
async function invokeSide(
  side: Side,
  kind: 'mkdir' | 'create_file' | 'rename' | 'remove' | 'copy',
  args: Record<string, string>,
) {
  if (side === 'local') {
    const cmd = ({ mkdir: 'mkdir', create_file: 'local_create_file', rename: 'local_rename', remove: 'local_remove', copy: 'local_copy' } as const)[kind]
    await invoke(cmd, args)
  } else {
    const cmd = ({ mkdir: 'sftp_mkdir', create_file: 'sftp_create_file', rename: 'sftp_rename', remove: 'sftp_remove', copy: 'sftp_copy' } as const)[kind]
    const backendId = activeSession.value?.backendId
    if (!backendId) throw new Error('未连接')
    const label = ({ mkdir: '新建文件夹', create_file: '新建文件', rename: '重命名/移动', remove: '删除', copy: '复制' } as const)[kind]
    const target = args.path ?? args.newPath ?? args.dst ?? args.oldPath ?? ''
    // 远程写操作统一走 sudo 回退包装：普通权限先直连 SFTP，权限不足再自动试免密 sudo / 弹密码框
    await invokeSftpWrite(cmd, args, backendId, label, target)
  }
}
function sortEntries(entries: FsEntry[], sort: SortState): FsEntry[] {
  return [...entries].sort((a, b) => {
    if (a.type !== b.type) return a.type === 'dir' ? -1 : 1
    let r = 0
    if (sort.key === 'name') r = a.name.localeCompare(b.name)
    if (sort.key === 'size') r = a.size - b.size
    if (sort.key === 'mtime') r = a.mtime.localeCompare(b.mtime)
    return r * sort.dir
  })
}
function fmtSize(bytes: number) {
  if (!bytes) return '—'
  if (bytes < 1024) return Math.round(bytes) + ' B'
  if (bytes < 1024 * 1024) return (bytes / 1024).toFixed(1) + ' KB'
  if (bytes < 1024 * 1024 * 1024) return (bytes / 1024 / 1024).toFixed(1) + ' MB'
  return (bytes / 1024 / 1024 / 1024).toFixed(2) + ' GB'
}
/* 两个字节数按同一单位成对格式化（已传输 / 总大小），单位取两者中较大者对应量级，
   避免浮点长小数与 "470 B / 1.0 KB" 这类单位错位：→ "0.5 KB / 1.0 KB" */
function fmtSizePair(a: number, b: number) {
  const max = Math.max(0, a, b)
  if (max < 1024) return `${Math.round(a)} B / ${Math.round(b)} B`
  if (max < 1024 * 1024) return `${(a / 1024).toFixed(1)} KB / ${(b / 1024).toFixed(1)} KB`
  if (max < 1024 * 1024 * 1024) return `${(a / 1048576).toFixed(1)} MB / ${(b / 1048576).toFixed(1)} MB`
  return `${(a / 1073741824).toFixed(2)} GB / ${(b / 1073741824).toFixed(2)} GB`
}
function crumbs(path: string) {
  const parts = path.split('/').filter(Boolean)
  const out: { label: string; path: string }[] = [{ label: '/', path: '/' }]
  let acc = ''
  parts.forEach(p => { acc += '/' + p; out.push({ label: p, path: acc }) })
  return out
}

/** 按全局设置过滤隐藏文件（. 开头）；开启时原样返回 */
function visibleEntries(list: FsEntry[]): FsEntry[] {
  return savedSettings.sftpShowHidden ? list : list.filter(e => !e.name.startsWith('.'))
}
const localEntries = computed(() => sortEntries(visibleEntries(localRaw.value), localSort.value))
const remoteEntries = computed(() => sortEntries(visibleEntries(remoteRaw.value), remoteSort.value))

/* ---- 传输队列：pending → running → success，同一时刻仅一个 running（串行）
   状态色规范：pending #606266 · running #409EFF · paused #E6A23C · error #F56C6C · success 项目绿 ---- */
type TransferStatus = 'pending' | 'running' | 'paused' | 'success' | 'error'
interface Transfer {
  id: number; name: string; dir: 'up' | 'down'
  size: number; pct: number; status: TransferStatus
  speed: number // 展示速率 B/s（真实传输由后端进度事件提供）
  /** 首次开始传输的墙钟时间戳（ms），用于完成事件 elapsed_ms；暂停时间计入 */
  startAt: number
  error?: string // 失败详情（查看错误弹窗展示）
  localPath?: string   // 本地绝对路径
  remotePath?: string  // 远端绝对路径
  /** 跨侧剪切粘贴：传输成功后要删除的源文件绝对路径 */
  cutSrc?: string
  /** ask 覆盖策略冲突弹窗的用户裁决（注入 policy.resolve 重投）：'overwrite' | 'skip' */
  resolve?: 'overwrite' | 'skip'
  /** 覆盖策略跳过（policy skip 或 ask 选跳过）：终态复用 success，备注显示「已跳过」 */
  skipped?: boolean
  /** 本次传输归属的会话（一条 SFTP 通道）：并发额度登记/释放按它配对，
   *  切换标签或断连后仍能对上号（见 lib/transferLedger） */
  ownerId?: string
  /** 编辑回写任务：无视 sftpOverwritePolicy 强制覆盖（副本就是要落回原文件，
   *  冲突已在回写前由「远端已变化」弹窗裁决过，不能再被跳过策略静默拦下） */
  forceOverwrite?: boolean
  /** 批次号：目录整棵传输（上传/下载）时同批任务共用一个批次号，
   *  用于整批完成提醒与整批取消（见 batchReg / batchSettle） */
  batchId?: string
  /** 本任务是否已计入批次统计（防止重复计数） */
  batchCounted?: boolean
  /** 任务终结回调（完成/失败/跳过/取消），参数为远端是否已写入：
   *  编辑回写用它归还 busy 标记并刷新远端基线，其他调用方不传 */
  onSettled?: (ok: boolean) => void
}

/* ---- 批次（目录整棵传输）登记：整批完成提醒 + 整批规模提示 ---- */
interface BatchEntry {
  /** 批次标题，如「下载文件夹 jpom」 */
  label: string
  /** 本批任务总数 */
  total: number
  ok: number
  skip: number
  fail: number
}
const batchReg = new Map<string, BatchEntry>()
let batchSeq = 0

/** 批次规模达到该数量时提示「耗时较长 + 可一键取消」 */
const BATCH_BIG_FILES = 20

/** 登记一个批次：label 为展示用标题，total 为本批任务数 */
function registerBatch(label: string, total: number): string {
  const id = `batch-${++batchSeq}`
  batchReg.set(id, { label, total, ok: 0, skip: 0, fail: 0 })
  return id
}

/** 批次内单个任务终结时计数；全部终结后给一次汇总提醒 */
function batchSettle(t: Transfer, outcome: 'ok' | 'skip' | 'fail' | 'cancel') {
  if (!t.batchId || t.batchCounted) return
  t.batchCounted = true
  const b = batchReg.get(t.batchId)
  if (!b) return
  if (outcome === 'ok') b.ok++
  else if (outcome === 'skip') b.skip++
  else if (outcome === 'fail') b.fail++
  else b.fail++
  b.total--
  if (b.total > 0) return
  batchReg.delete(t.batchId!)
  const parts = [`${b.ok} 个成功`]
  if (b.skip) parts.push(`${b.skip} 个跳过`)
  if (b.fail) parts.push(`${b.fail} 个失败/取消`)
  toast(`${b.label}完成：${parts.join('，')}`, b.fail ? 'warn' : 'ok', 3400)
}
const transfers = ref<Transfer[]>([])
let seq = 0

/** 后端 SFTP 进度事件载荷 */
interface TransferProgress {
  taskId: number
  transferred: number
  total: number
  speed: number
  done: boolean
}

/** 全局 SFTP 设置 → 每次调用的传输策略：Rust 侧刻意不读 app_config.json，
 *  行为策略全部由前端 invoke 时传参（见 src-tauri/src/ssh/sftp.rs TransferPolicy）；
 *  resolve 为 ask 冲突弹窗后的逐任务裁决（正常重投时携带） */
function transferPolicy(resolve?: 'overwrite' | 'skip') {
  return {
    overwritePolicy: savedSettings.sftpOverwritePolicy,
    uploadTemp: savedSettings.sftpUploadTemp,
    preserveMeta: savedSettings.sftpPreserveMeta,
    resumeCheck: savedSettings.sftpResumeCheck,
    verifyHash: savedSettings.sftpVerifyHash,
    resolve: resolve ?? null,
    // 两道带宽上限（KB/s，0=不限）：全局桶按 (主机:端口, 用户) 跨标签页共享，
    // 任务桶只约束本任务；实际节流在 src-tauri/src/ssh/sftp.rs Throttle
    globalRateKb: Math.max(0, Math.trunc(savedSettings.sftpGlobalRateKb) || 0),
    taskRateKb: Math.max(0, Math.trunc(savedSettings.sftpTaskRateKb) || 0),
  }
}

/** 解析 SFTP_CONFLICT 协议错误：`SFTP_CONFLICT: {目标路径}|{远端大小}|{本地大小}`
 *  （前缀协议见 src-tauri/src/ssh/mod.rs SftpConflict，同 HOSTKEY_UNKNOWN 惯例） */
function parseSftpConflict(
  msg: string,
): { path: string; remoteSize: number; localSize: number } | null {
  // 贪婪 path：容忍路径中含 '|' 的极端文件名
  const m = /^SFTP_CONFLICT:\s*(.+)\|(\d+)\|(\d+)$/.exec(msg)
  if (!m) return null
  return { path: m[1]!, remoteSize: Number(m[2]), localSize: Number(m[3]) }
}

/** 解析 SFTP_VERIFY_FAILED 协议错误：payload 为 `…{源摘要} ≠ …{目标摘要}`，
 *  摘要为 64 位小写 hex（前缀协议见 src-tauri/src/ssh/mod.rs SftpVerifyFailed） */
function parseSftpVerifyFailure(msg: string): { expect: string; actual: string } | null {
  if (!msg.startsWith('SFTP_VERIFY_FAILED:')) return null
  const ds = msg.match(/[0-9a-f]{64}/g)
  if (!ds || ds.length < 2) return { expect: '', actual: msg.slice('SFTP_VERIFY_FAILED:'.length).trim() }
  return { expect: ds[0]!, actual: ds[1]! }
}

/** 本次是否真的做了整文件 SHA256 校验：与后端 verify_required 同规则
 *  （显式开启 verifyHash，或 resumeCheck=sha256 隐含强制），且 0 字节后端跳过。
 *  完成事件的 verify 字段与队列备注据此如实标注，不再无条件报「校验通过」 */
function verifyRan(t: Transfer) {
  return t.size > 0 && (savedSettings.sftpVerifyHash || savedSettings.sftpResumeCheck === 'sha256')
}

/** 上传黑名单（设置项 sftpBlacklist，一行一条 glob）：命中的文件不创建上传任务。
 *  只支持 * 与 ? 两个通配符，按**文件名**（不含目录）匹配且大小写不敏感——macOS
 *  与 Windows 目录里常混有 .DS_Store / Thumbs.db 这类系统文件，故设置项缺省就带这两条 */
function isBlacklistedName(name: string): boolean {
  return matchesGlobList(savedSettings.sftpBlacklist, name)
}

/** 下载过滤（设置项 sftpDownloadFilter，一行一条 glob）：命中的文件不创建下载任务。
 *  匹配规则与上传黑名单一致（按文件名、大小写不敏感，仅支持 * 与 ?），仅作用于下载方向 */
function isDownloadFilteredName(name: string): boolean {
  return matchesGlobList(savedSettings.sftpDownloadFilter, name)
}

function matchesGlobList(raw: string | undefined, name: string): boolean {
  const patterns = String(raw ?? '')
    .split('\n')
    .map(p => p.trim())
    .filter(p => p !== '')
  if (!patterns.length) return false
  const lower = name.toLowerCase()
  return patterns.some(p => globToRe(p).test(lower))
}

function globToRe(glob: string): RegExp {
  const src = [...glob.toLowerCase()]
    .map(ch =>
      ch === '*' ? '[^/]*'
        : ch === '?' ? '[^/]'
          : '\\.^$+{}()|[]'.includes(ch) ? '\\' + ch : ch,
    )
    .join('')
  return new RegExp('^' + src + '$')
}

const runningCount = computed(() => transfers.value.filter(t => t.status === 'running').length)
const pendingCount = computed(() => transfers.value.filter(t => t.status === 'pending').length)
const pausedCount = computed(() => transfers.value.filter(t => t.status === 'paused').length)
const successCount = computed(() => transfers.value.filter(t => t.status === 'success').length)

/* 筛选：全部 / 上传 / 下载 / 已完成；倒序展示，最新入队的任务排在最上面 */
const queueFilter = ref<'all' | 'up' | 'down' | 'done'>('all')
const filteredTransfers = computed(() => {
  const f = queueFilter.value
  return transfers.value
    .filter(t =>
      f === 'all' ? true
      : f === 'done' ? t.status === 'success'
      : t.dir === f,
    )
    .slice()
    .reverse()
})

/* 传输记录浮层：由顶栏按钮点开，绝对定位覆盖在文件区右上，不再常驻底部占空间。
   tabs(28) + list(弹性)，最大高度受 .sftp 容器约束 */
const queueOpen = ref(false)

function toggleQueue() {
  queueOpen.value = !queueOpen.value
}

/** 浮层外点击 / Esc 关闭。用 capture 阶段的 document 监听：
 *  不遮蔽下层，拖拽上传等指针行为照常可用（透明遮罩会挡住文件区的 drop 事件） */
function onQueueDismiss(e: MouseEvent | KeyboardEvent) {
  if (e.type === 'keydown') {
    if ((e as KeyboardEvent).key !== 'Escape') return
    queueOpen.value = false
    return
  }
  const el = e.target as HTMLElement | null
  if (!el) return
  if (el.closest('.queue-pop') || el.closest('.queue-trigger')) return
  queueOpen.value = false
}

watch(queueOpen, on => {
  if (on) {
    document.addEventListener('mousedown', onQueueDismiss, true)
    document.addEventListener('keydown', onQueueDismiss, true)
  } else {
    document.removeEventListener('mousedown', onQueueDismiss, true)
    document.removeEventListener('keydown', onQueueDismiss, true)
  }
})

/** 顶栏按钮上的一行进度摘要：优先进行中任务（方向/状态/百分比/速率），
 *  否则按 等待 → 暂停 → 失败 → 完成 汇总；空闲留空。浮层收起时靠它保留进度可见性。
 *  这里不铺文件名：一长串 `ZCode-3.16.3-mac-arm64.dmg` 会把顶栏挤爆，
 *  而顶栏只需要「有没有在传、传到几成」，具体是哪个文件在队列浮层里看。 */
const queueSummary = computed(() => {
  const list = transfers.value
  if (!list.length) return ''
  const r = list.find(t => t.status === 'running')
  if (r) {
    const arrow = r.dir === 'up' ? '↑' : '↓'
    const speed = r.speed > 0 ? ' · ' + fmtSpeed(r.speed) : ''
    // 同一方向有多项（目录整棵传输）时补整批计数：单个文件的百分比
    // 反映不了「还剩多少」，整批的 已终结/总数 才是用户关心的
    const same = list.filter(t => t.dir === r.dir)
    const done = same.filter(t => t.status === 'success' || t.status === 'error').length
    const scope = same.length > 1 ? ` ${done}/${same.length}` : ''
    return `${arrow} 传输中 ${Math.floor(Math.min(100, r.pct))}%${scope}${speed}`
  }
  const pending = list.filter(t => t.status === 'pending').length
  if (pending) return `等待中 ${pending} 项`
  const paused = list.filter(t => t.status === 'paused').length
  if (paused) return `已暂停 ${paused} 项`
  const failed = list.filter(t => t.status === 'error').length
  if (failed) return `${failed} 项失败`
  const done = list.filter(t => t.status === 'success').length
  return done ? `已完成 ${done} 项` : ''
})

function fmtSpeed(bps: number) {
  if (!bps || bps <= 0) return '0 B/s'
  return fmtSize(bps) + '/s'
}
/* 状态文案 */
function statusText(t: Transfer) {
  return ({ pending: '等待中', running: '传输中', paused: '已暂停', success: '已完成', error: '失败' } as const)[t.status]
}
/* 队列内展示名 */
function taskName(t: Transfer) {
  return t.name
}
/* 已传输字节数 */
function doneBytes(t: Transfer) {
  return Math.min(t.size, Math.max(0, t.size * Math.min(100, Math.max(0, t.pct)) / 100))
}
/* 字节信息：已传 / 总大小 */
function bytesText(t: Transfer) {
  return fmtSizePair(doneBytes(t), t.size)
}
/* 速率：仅传输中 */
function rateText(t: Transfer) {
  return t.status === 'running' && t.speed > 0 ? fmtSpeed(t.speed) : ''
}
/* 备注：传输中显剩余时间，完成显校验通过，失败显错误，其余留空 */
function noteText(t: Transfer) {
  if (t.status === 'running' && t.speed > 0 && t.pct < 100) {
    const sec = (t.size - doneBytes(t)) / t.speed
    if (isFinite(sec) && sec >= 1) {
      if (sec < 60) return '剩 ' + Math.ceil(sec) + ' 秒'
      if (sec < 3600) return '剩 ' + Math.ceil(sec / 60) + ' 分'
      return '剩 ' + (sec / 3600).toFixed(1) + ' 时'
    }
  }
  if (t.status === 'success') {
    if (t.skipped) return '已跳过（目标已存在）'
    return verifyRan(t) ? '校验通过' : '传输完成'
  }
  if (t.status === 'error') return t.error || '传输失败'
  return ''
}
/* 右侧状态文案 */
function stateText(t: Transfer) {
  return statusText(t)
}

function startTask(
  dir: 'up' | 'down', name: string, size: number,
  extra: {
    localPath: string; remotePath: string; cutSrc?: string
    forceOverwrite?: boolean; onSettled?: (ok: boolean) => void
    /** 覆盖归属会话：编辑回写可能在用户切到别的主机后才触发，任务要回到文件所属那台 */
    ownerId?: string
    /** 批次号：目录整棵传输时同批共用，用于整批完成提醒 */
    batchId?: string
  },
) {
  /* 不自动弹出传输记录浮层：入队后顶栏按钮的 LED / 数量 / 摘要已足够反馈，
     自动弹出会盖住文件区，批量传输与编辑器回写时尤其打扰 */
  transfers.value.push({
    id: ++seq, name, dir, size, pct: 0, status: 'pending', speed: 0, startAt: 0,
    localPath: extra.localPath,
    remotePath: extra.remotePath,
    cutSrc: extra.cutSrc,
    forceOverwrite: extra.forceOverwrite,
    onSettled: extra.onSettled,
    batchId: extra.batchId,
    // 归属会话在入队时定死：切到别的标签页后，本任务仍回到自己那台主机执行
    ownerId: extra.ownerId ?? activeSession.value?.backendId,
  })
  reportLog('info', SFTP_TRANSFER_ENQUEUE, `${dir === 'up' ? '上传' : '下载'}加入队列`, {
    name, size, dir, from: extra.localPath, to: extra.remotePath,
  })
  pumpQueue()
}

/** 并发上限兜底：设置项被填成 0/负数/非数字时按 1 处理——
 *  填 0 的语义是「不要并发」，而不是「永远不启动队列」 */
function concurrencyCap(v: number): number {
  return Math.max(1, Math.trunc(v) || 0)
}

let pumpTimer: ReturnType<typeof setTimeout> | null = null
/** 槽位被别的标签页占着时定时回来再看一眼（对侧任务结束不会回调本面板） */
function schedulePump(ms = 1000) {
  if (pumpTimer) return
  pumpTimer = setTimeout(() => {
    pumpTimer = null
    pumpQueue()
  }, ms)
}

/** 队列闸门：在并发上限内尽量多地启动等待中的任务。
 *  两级上限（设置 → SFTP）：全局 = 跨所有标签页的在飞总数，
 *  单主机 = 同一会话（一条 SFTP 通道）的在飞数。
 *  任务按**入队时的会话**（ownerId）分组派发：传输队列是单个跨标签页常驻的面板共享的，
 *  切到别的主机后，仍在等待的任务要回到自己那台主机执行，而不是切过去的当前会话。
 *  每个任务的实际传输在 runTask 里，完成/失败/跳过后回到这里续链。 */
function pumpQueue() {
  const globalFree = () =>
    Math.max(0, concurrencyCap(savedSettings.sftpGlobalConcurrency) - runningTotal())
  let free = globalFree()
  let started = false
  // 入队时未连接（ownerId 缺失）的任务也要放行，让它立刻以「未建立 SSH 连接」失败
  const owners: (string | undefined)[] = []
  for (const t of transfers.value) {
    if (t.status === 'pending' && !owners.includes(t.ownerId)) owners.push(t.ownerId)
  }
  for (const owner of owners) {
    if (!owner) {
      for (const t of transfers.value) {
        if (t.status === 'pending' && !t.ownerId) void runTask(t, '')
      }
      continue
    }
    const hostFree = Math.max(
      0,
      concurrencyCap(savedSettings.sftpHostConcurrency) - runningOnBackend(owner),
    )
    // n 是本会话这一轮还能起的任务数：每起一个都要减，否则只受全局额度约束，
    // 「单主机最大并发」会被一次派发绕过（队列里有 N 个等待任务就全启动）
    let n = Math.min(free, hostFree)
    for (const t of transfers.value) {
      if (n <= 0) break
      if (t.status !== 'pending' || t.ownerId !== owner) continue
      void runTask(t, owner)
      free--
      n--
      started = true
    }
  }
  // 仍有等待任务 = 槽位被占（本面板之外的任务结束不会回调本面板），定时回来看一眼
  if (!started || free <= 0) {
    if (transfers.value.some(t => t.status === 'pending')) schedulePump()
  }
}

/** 单个任务的传输过程：状态流转 + 重试 + 冲突裁决。进度由后端 Channel 流式推送。 */
async function runTask(t: Transfer, backendId: string) {
  if (!backendId) {
    // 入队时就没有活动会话：直接判失败，不占用任何并发槽位
    t.status = 'error'
    t.error = '未建立 SSH 连接'
    reportLog('error', SFTP_TRANSFER_FAILED, `${t.dir === 'up' ? '上传' : '下载'}失败`, {
      name: t.name, err: '未建立 SSH 连接', transferred: 0, total: t.size,
    })
    toast(`传输失败：${taskName(t)}`, 'warn', 2200)
    return
  }
  t.status = 'running'
  t.ownerId = backendId
  markTransferRunning(backendId, t.id)
  if (t.startAt === 0) t.startAt = Date.now() // 仅首次开始计时；暂停后续传不重置
  const dirLabel = t.dir === 'up' ? '上传' : '下载'
  // pct > 0 为暂停/重试后的恢复，不再重复"开始"提示
  if (t.pct > 0) {
    reportLog('debug', SFTP_TRANSFER_RESUME, `${dirLabel}继续`, {
      name: t.name, pct: Math.floor(t.pct),
    })
  } else {
    reportLog('info', SFTP_TRANSFER_START, `${dirLabel}开始`, {
      name: t.name, size: t.size, resume_from: 0,
    })
    // 批次任务不逐条弹提示：几千个文件的目录传输会把屏幕刷爆。
    // 进度看「传输记录」台账，整批结果由批次汇总提醒给出。
    if (!t.batchId) toast(`开始${dirLabel}：${taskName(t)}`, 'info', 1700)
  }

  const settle = (ok: boolean) => {
    clearTransferRunning(backendId, t.id)
    t.speed = 0
    void pumpQueue()
    // 回写调用方靠这个回调结束本轮跟踪（刷新基线 / 允许下一次保存再触发）
    t.onSettled?.(ok)
  }
  const failTask = (msg: string) => {
    t.status = 'error'
    t.error = msg
    reportLog('error', SFTP_TRANSFER_FAILED, `${dirLabel}失败`, {
      name: t.name, err: msg, transferred: Math.round(t.size * t.pct / 100), total: t.size,
    })
    if (!t.batchId) toast(`${dirLabel}失败：${msg.length > 96 ? msg.slice(0, 96) + '…' : msg}`, 'warn', 3600)
    batchSettle(t, 'fail')
    settle(false)
  }
  const finishTask = () => {
    t.pct = 100
    t.status = 'success'
    // 清零前捕获最后一帧速率（后端按滑动窗口计算的瞬时速率）
    const finalSpeedBps = t.speed
    reportLog('info', SFTP_TRANSFER_COMPLETE, `${dirLabel}完成`, {
      name: t.name, size: t.size,
      elapsed_ms: t.startAt ? Date.now() - t.startAt : 0,
      speed_bps: finalSpeedBps, verify: verifyRan(t) ? 'pass' : 'none',
    })
    if (!t.batchId) toast(`${dirLabel}完成：${taskName(t)}`, 'ok', 2000)
    // 跨侧剪切粘贴：传输成功后删除源文件（失败仅记日志，目标已完整）
    if (t.cutSrc) {
      if (t.dir === 'up') {
        void invoke('local_remove', { path: t.cutSrc })
          .catch(e => reportLog('error', SFTP_MANAGE_REMOVE, '剪切源删除失败', { path: t.cutSrc, err: String(e) }))
      } else {
        void invoke('sftp_remove', { sessionId: backendId, path: t.cutSrc })
          .catch(e => reportLog('error', SFTP_MANAGE_REMOVE, '剪切源删除失败', { path: t.cutSrc, err: String(e) }))
      }
    }
    // 传输完成自动刷新对侧目录，免去手动点刷新：上传→远端，下载→本地
    if (t.dir === 'up') void loadRemote(remotePath.value)
    else void loadLocal(localPath.value)
    batchSettle(t, 'ok')
    settle(true)
  }

  const skipTask = () => {
    // 覆盖策略跳过（policy skip / ask 弹窗选跳过）：未传字节但任务正常终结，
    // 复用 success 终态并以 skipped 标记区分备注文案，不判失败
    t.status = 'success'
    t.skipped = true
    t.pct = 100
    reportLog('info', SFTP_TRANSFER_COMPLETE, `${dirLabel}已跳过（目标已存在）`, {
      name: t.name, size: t.size,
      elapsed_ms: t.startAt ? Date.now() - t.startAt : 0,
      verify: 'skipped',
    })
    if (!t.batchId) toast(`${dirLabel}跳过：${taskName(t)}`, 'info', 2000)
    batchSettle(t, 'skip')
    settle(false)
  }

  if (!t.localPath || !t.remotePath) { failTask('传输路径缺失'); return }
  const cmd = t.dir === 'up' ? 'sftp_upload' : 'sftp_download'
  // 每个任务独立 Channel：后端流式推送进度，前端 onmessage 按 taskId 更新对应任务
  const channel = new Channel<TransferProgress>()
  channel.onmessage = (p) => {
    // 任务已终结（完成/跳过/失败/移除）后的收尾包竞态：不回写终态任务
    if (t.status !== 'running') return
    if (p.total > 0) t.size = p.total
    t.pct = p.total > 0 ? (p.transferred / p.total) * 100 : (p.done ? 100 : t.pct)
    t.speed = p.speed
  }
  const buildArgs = (resolve?: 'overwrite' | 'skip', sudoPassword?: string) => {
    // 编辑回写：强制覆盖 + 关掉断点续传。副本与远端常年只差几个字节、大小不变，
    // 而 resume 开启时后端有一条「目标已存在且与本地等大 → 视为已完成」的快路径，
    // 会把这次保存直接判成不用传（详见 src-tauri/src/ssh/sftp.rs upload_file 的快路径）
    const policy = t.forceOverwrite
      ? { ...transferPolicy(resolve), overwritePolicy: 'overwrite' as const }
      : transferPolicy(resolve)
    const resume = t.forceOverwrite ? false : savedSettings.sftpResume
    const baseArgs = t.dir === 'up'
      ? { sessionId: backendId, taskId: t.id, localPath: t.localPath, remotePath: t.remotePath, chunkKb: savedSettings.sftpChunkKb, resume, policy, channel }
      : { sessionId: backendId, taskId: t.id, remotePath: t.remotePath, localPath: t.localPath, chunkKb: savedSettings.sftpChunkKb, resume, policy, channel }
    return sudoPassword !== undefined ? { ...baseArgs, sudoPassword } : baseArgs
  }

  const maxRetry = Math.max(0, Math.trunc(savedSettings.sftpRetryCount) || 0)
  const retryWait = Math.max(0, Math.trunc(savedSettings.sftpRetryIntervalMs) || 0)
  // ask 冲突弹窗一轮封顶：用户裁决重投后若再回冲突（理论不可达）按失败处理，防弹窗死循环
  let conflictAsked = false
  let attempt = 0
  for (;;) {
    try {
      if (t.dir === 'up') {
        // 上传到 root 目录时：普通 SFTP 先试，权限不足由 withSudoRetry 弹 sudo 密码框，
        // 拿到密码后后端走 /tmp 暂存 + sudo 落位（覆盖确认在上面冲突分支已完成）
        await withSudoRetry(backendId, t.remotePath, '上传', pw => invoke(cmd, buildArgs(t.resolve, pw)))
      } else {
        await invoke(cmd, buildArgs(t.resolve))
      }
      finishTask()
      break
    } catch (e) {
      const msg = String(e)
      // 用户主动取消：静默移除，不弹失败 toast
      if (msg.includes('已取消') || msg.includes('Cancelled')) {
        t.status = 'error'
        t.error = '已取消'
        transfers.value = transfers.value.filter(x => x.id !== t.id)
        reportLog('warn', SFTP_TRANSFER_CANCEL, `${dirLabel}已取消`, {
          name: t.name, transferred: Math.round(t.size * t.pct / 100), total: t.size,
        })
        batchSettle(t, 'cancel')
        settle(false)
      } else if (msg.startsWith('SFTP_SKIPPED:')) {
        skipTask()
      } else if (parseSftpConflict(msg) && !conflictAsked) {
        conflictAsked = true
        const cf = parseSftpConflict(msg)!
        // 目标侧/来源侧大小随方向解释（payload 固定为 远端大小|本地大小）
        const exist = t.dir === 'up' ? cf.remoteSize : cf.localSize
        const src = t.dir === 'up' ? cf.localSize : cf.remoteSize
        const ok = await confirmDialog(
          `${t.dir === 'up' ? '远端' : '本地'}已存在同名文件：${t.name}（现有 ${fmtSize(exist)}，本次 ${fmtSize(src)}）。确定覆盖重传；跳过则保留现有文件不动。`,
          '文件已存在',
          { confirmText: '覆盖', cancelText: '跳过' },
        )
        // 裁决注入 policy.resolve 重投同一任务（后端按裁决覆盖或跳过）
        t.resolve = ok ? 'overwrite' : 'skip'
        continue
      } else if (parseSftpVerifyFailure(msg)) {
        // 字节传完但整文件 SHA256 两侧不一致：目标内容不可信，任务判失败并显著告警。
        // 后端已落 sftp.transfer.verify_failed（带两侧摘要），前端补按任务定位的失败事件
        const vf = parseSftpVerifyFailure(msg)!
        t.status = 'error'
        t.error = msg.slice('SFTP_VERIFY_FAILED:'.length).trim()
        reportLog('error', SFTP_TRANSFER_FAILED, `${dirLabel}完整性校验失败`, {
          name: t.name, reason: 'verify_failed', expect: vf.expect, actual: vf.actual,
          transferred: Math.round(t.size * t.pct / 100), total: t.size,
        })
        toast(`校验失败：${taskName(t)}（字节已传完但哈希不一致）`, 'err', 3200)
        settle(false)
      } else if (isTransientError(msg) && attempt < maxRetry) {
        // 网络/通道类瞬时错误：等待后自动重投。断点续传开着时后端从半截文件续接，
        // 故不清零 pct；重投前再确认任务未被用户取消/移除
        attempt++
        const note = `第 ${attempt}/${maxRetry} 次重试（${retryWait}ms 后）：${msg}`
        reportLog('warn', SFTP_TRANSFER_RETRY, `${dirLabel}失败，自动重试`, {
          name: t.name, attempt, max: maxRetry, wait_ms: retryWait, err: msg,
          transferred: Math.round(t.size * t.pct / 100), total: t.size,
        })
        t.error = note
        toast(`${dirLabel}中断，${note}`, 'warn', 2400)
        if (retryWait > 0) await new Promise(r => setTimeout(r, retryWait))
        if (t.status !== 'running' || !transfers.value.some(x => x.id === t.id)) {
          clearTransferRunning(backendId, t.id)
          void pumpQueue()
          // 任务被暂停/取消而中断：同样要归还回写跟踪的 busy，否则该文件永不再同步
          if (t.status !== 'running') t.onSettled?.(false)
          return
        }
        continue
      } else {
        failTask(msg)
      }
      break
    }
  }
}

/** 可自动重试的瞬时错误判定：用户意图类（取消/跳过/冲突待裁决）、业务拒绝类
 *  （体积超限）、完整性失败与本地参数错误都不该自动重投——重试只会重复同一个
 *  已被明确否决的结果，还可能覆盖用户刚改过的目标文件。
 *  未连接/路径缺失同理：等用户动作，不是等网络恢复。 */
function isTransientError(msg: string): boolean {
  if (msg.includes('已取消') || msg.includes('Cancelled')) return false
  if (msg.startsWith('SFTP_SKIPPED:') || msg.startsWith('SFTP_CONFLICT:')) return false
  if (msg.startsWith('SFTP_VERIFY_FAILED:')) return false
  if (isSudoRequired(msg)) return false
  if (msg.includes('超过 AI 传输上限')) return false
  if (msg === '未建立 SSH 连接' || msg === '传输路径缺失') return false
  return true
}

/** 取消/移除任务：进行中的任务先通知后端取消，再出队启动下一个 */
function removeTask(t: Transfer) {
  if (t.status === 'running') {
    // 控制指令跟着任务所属会话发，切了标签页也不会误伤另一台主机的同名 taskId
    if (t.ownerId) {
      void invoke('sftp_transfer_cancel', { sessionId: t.ownerId, taskId: t.id }).catch(() => {})
    }
  }
  transfers.value = transfers.value.filter(x => x.id !== t.id)
  reportLog('warn', SFTP_TRANSFER_CANCEL, `${t.dir === 'up' ? '上传' : '下载'}${t.status === 'success' ? '记录移除' : '已取消'}`, {
    name: t.name, transferred: Math.round(t.size * t.pct / 100), total: t.size,
  })
  if (t.status !== 'success') batchSettle(t, 'cancel')
  if (t.status === 'running') void pumpQueue()
}

/** 全部取消：停掉本面板所有未终结的任务。
 *  批量下载几千个文件时，逐条点 ✕ 不可行——这里一次清掉：
 *  进行中 → 通知后端取消（invoke 以「已取消」失败，回到统一的收尾路径），
 *  排队/暂停 → 直接出队。已完成的任务保留在台账里。 */
function cancelAllTasks() {
  const active = transfers.value.filter(
    t => t.status === 'running' || t.status === 'pending' || t.status === 'paused',
  )
  if (!active.length) return
  for (const t of active) {
    if (t.ownerId) {
      void invoke('sftp_transfer_cancel', { sessionId: t.ownerId, taskId: t.id }).catch(() => {})
    }
    // 排队/暂停的任务没有在飞 invoke，直接出队；进行中的由后端取消回调收尾
    if (t.status !== 'running') {
      transfers.value = transfers.value.filter(x => x.id !== t.id)
      batchSettle(t, 'cancel')
    }
  }
  void pumpQueue()
  toast(`已取消 ${active.length} 个传输任务`, 'warn', 2600)
  reportLog('warn', SFTP_TRANSFER_CANCEL, '全部取消', {
    count: active.length, dir: active[0]!.dir,
  })
}

/** 暂停任务：通知后端暂停开关，invoke 仍挂起（保留串行槽位避免并发） */
function pauseTask(t: Transfer) {
  if (t.status === 'running') {
    if (t.ownerId) {
      void invoke('sftp_transfer_pause', { sessionId: t.ownerId, taskId: t.id, paused: true }).catch(() => {})
    }
    t.status = 'paused'
    t.speed = 0
    reportLog('warn', SFTP_TRANSFER_PAUSE, '已暂停', { name: t.name, pct: Math.floor(t.pct) })
  } else if (t.status === 'pending') {
    t.status = 'paused'
    reportLog('warn', SFTP_TRANSFER_PAUSE, '排队任务已挂起', { name: t.name, pct: 0 })
  }
}
/** 继续任务：通知后端恢复并直接回到 running（invoke 仍在） */
function resumeTask(t: Transfer) {
  if (t.status !== 'paused') return
  if (t.ownerId) {
    void invoke('sftp_transfer_pause', { sessionId: t.ownerId, taskId: t.id, paused: false }).catch(() => {})
  }
  t.status = 'running'
  // 与暂停（WARN）配对的显式用户动作，INFO 保证默认级别下可见
  reportLog('info', SFTP_TRANSFER_RESUME, `${t.dir === 'up' ? '上传' : '下载'}继续`, {
    name: t.name, pct: Math.floor(t.pct),
  })
}
/** 失败任务重试：进度归零、清错误后重新入队 */
function retryTask(t: Transfer) {
  if (t.status !== 'error') return
  t.pct = 0
  t.speed = 0
  t.error = undefined
  t.status = 'pending'
  reportLog('info', SFTP_TRANSFER_ENQUEUE, `${t.dir === 'up' ? '上传' : '下载'}重新加入队列`, {
    name: t.name, size: t.size, dir: t.dir, from: t.localPath, to: t.remotePath,
  })
  void pumpQueue()
}
/** 打开目录：下载完成 → 在系统文件管理器里定位到刚落地的文件；
 *  上传完成 → 远端目录本机打不开，改为关掉记录浮层、把远端面板导航过去 */
function openTaskDir(t: Transfer) {
  if (t.status !== 'success') return
  if (t.dir === 'down') {
    if (!isTauri) { toast('浏览器模式下无法打开本机目录', 'warn'); return }
    if (!t.localPath) { toast('该任务没有记录本机落点', 'warn'); return }
    revealItemInDir(t.localPath).catch(e => toast(`打开所在目录失败：${String(e)}`, 'warn', 2600))
    return
  }
  if (!t.remotePath) return
  const dir = parentPath(t.remotePath)
  queueOpen.value = false
  remotePath.value = dir
  remoteSelected.value = new Set()
  void loadRemote(dir)
  toast(`已跳转到远端 ${dir}`, 'info', 2000)
}
/** 头部批量操作：全部暂停 / 全部继续（独立按钮） */
function pauseAllTasks() {
  transfers.value.forEach(t => { if (t.status === 'running' || t.status === 'pending') pauseTask(t) })
}
function resumeAllTasks() {
  transfers.value.forEach(t => { if (t.status === 'paused') resumeTask(t) })
}

/** 清空已完成任务（进行中/排队中保留） */
function clearDoneTasks() {
  transfers.value = transfers.value.filter(t => t.status !== 'success')
}

/** 当前侧选中的条目 */
function selectedEntries(side: 'local' | 'remote'): FsEntry[] {
  const list = side === 'local' ? localRaw.value : remoteRaw.value
  const sel = side === 'local' ? localSelected.value : remoteSelected.value
  return list.filter(e => sel.has(e.name))
}

/** 各侧选中条目数（文件与目录），供 header 传输按钮状态/角标显示 */
const localSel = computed(() => selectedEntries('local'))
const remoteSel = computed(() => selectedEntries('remote'))

/** 将一个选中条目入队：只铺单个上传文件。目录改走整棵递归（uploadLocalPaths），
 *  下载由 onDownload 统一处理（含重名自动追加 (1) 后缀）。
 *  返回值供调用方汇总提示：'ok' 已入队 / 'dir' 目录不走这条路 / 'blocked' 命中上传黑名单 */
function enqueueEntry(dir: 'up' | 'down', e: FsEntry): 'ok' | 'dir' | 'blocked' {
  if (e.type === 'dir') {
    toast('目录请改用「上传」/「下载」按钮整棵传输', 'warn')
    return 'dir'
  }
  if (dir === 'up' && isBlacklistedName(e.name)) {
    reportLog('info', SFTP_TRANSFER_BLOCKED, '上传命中黑名单，未创建任务', {
      name: e.name, size: e.size, dir, reason: 'blacklist',
      from: joinPath(localPath.value, e.name),
    })
    return 'blocked'
  }
  startTask(dir, e.name, e.size, {
    localPath: joinPath(localPath.value, e.name),
    remotePath: joinPath(remotePath.value, e.name),
  })
  return 'ok'
}

/** 下载落点目录已有名字 + 在飞下载任务占用的名字（排队中尚未落盘） */
async function downloadTakenNames(base: string): Promise<Set<string>> {
  let taken: Set<string>
  try {
    taken = await listNamesAt('local', base)
  } catch {
    taken = new Set()
  }
  const nb = normPath(base)
  for (const t of transfers.value) {
    if (t.dir !== 'down' || !t.localPath) continue
    if (t.status !== 'pending' && t.status !== 'running' && t.status !== 'paused') continue
    const np = normPath(t.localPath)
    if (!np.startsWith(nb + '/')) continue
    const top = np.slice(nb.length + 1).split('/')[0]
    if (top) taken.add(top)
  }
  return taken
}

/** 下载重名自动追加 (1)、(2) 后缀：a.txt → a (1).txt，a.tar.gz → a.tar (1).gz；
 *  无扩展名或点开头文件 → name (1)。返回选定的本地名并登记进 taken */
function pickDownloadName(taken: Set<string>, name: string) {
  const localName = taken.has(name) ? freeNameIn(taken, name) : name
  taken.add(localName)
  return localName
}

function onUpload() {
  if (!connected.value) { toast('请先建立 SSH 连接', 'warn'); return }
  const entries = selectedEntries('local')
  if (!entries.length) { toast('请先在左侧选择文件', 'warn'); return }
  // 目录走整棵递归上传（与拖拽同一条路径），单文件走原有直接入队
  const dirs = entries.filter(e => e.type === 'dir').map(e => joinPath(localPath.value, e.name))
  const blocked = entries.filter(e => e.type !== 'dir' && isBlacklistedName(e.name)).length
  entries.filter(e => e.type !== 'dir').forEach(e => enqueueEntry('up', e))
  // 静默丢弃会让用户以为文件在队列里，这里给出被拦下的数量（黑名单在设置 → SFTP）
  if (blocked) toast(`${blocked} 个文件命中上传黑名单，未创建任务`, 'info', 2200)
  if (dirs.length) void uploadLocalPaths(dirs)
  localSelected.value = new Set()
}
/** 把远端条目下载到指定本地目录：文件直接入队，目录整棵递归（重名自动追加 (1) 后缀） */
async function downloadEntriesTo(entries: FsEntry[], base: string) {
  const remoteBase = remotePath.value
  // 目录与文件共用同一张重名表：下载到已有同名文件/文件夹时自动追加 (1)、(2) 后缀
  const taken = await downloadTakenNames(base)
  const dirs = entries.filter(e => e.type === 'dir')
  const files = entries.filter(e => e.type !== 'dir')
  // 下载过滤：命中的文件跳过不入队，并汇总提示（过滤规则在设置 → SFTP）
  let blocked = 0
  for (const e of files) {
    if (!isDownloadFilteredName(e.name)) continue
    blocked++
    reportLog('info', SFTP_TRANSFER_BLOCKED, '下载命中过滤规则，未创建任务', {
      name: e.name, size: e.size, dir: 'down', reason: 'download_filter',
      from: joinPath(remotePath.value, e.name),
    })
  }
  for (const e of files) {
    if (isDownloadFilteredName(e.name)) continue
    const localName = pickDownloadName(taken, e.name)
    startTask('down', localName, e.size, {
      localPath: joinPath(base, localName),
      remotePath: joinPath(remoteBase, e.name),
    })
  }
  // 目录走整棵递归下载（与上传对称）
  if (dirs.length) {
    await downloadRemotePaths(
      dirs.map(e => joinPath(remoteBase, e.name)),
      { base, taken },
    )
  }
  if (blocked) toast(`${blocked} 个文件命中下载过滤规则，未创建任务`, 'info', 2200)
}

async function onDownload() {
  if (!connected.value) { toast('请先建立 SSH 连接', 'warn'); return }
  const entries = selectedEntries('remote')
  if (!entries.length) { toast('请先在右侧选择文件', 'warn'); return }
  await downloadEntriesTo(entries, localPath.value)
  remoteSelected.value = new Set()
}

/** 右键「下载到…」：弹系统目录面板选落点，只把本次选中的文件/文件夹下到那里；
 *  不改变顶栏/设置里的默认下载目录（一次性落点），重名同样自动追加 (1) 后缀。 */
async function downloadToPickedDir(entries: FsEntry[]) {
  if (!connected.value) { toast('请先建立 SSH 连接', 'warn'); return }
  if (!entries.length) return
  if (!isTauri) { toast('浏览器模式下无法选择本机目录', 'warn'); return }
  try {
    const picked = await open({ directory: true, title: '选择下载保存目录', defaultPath: localPath.value })
    if (typeof picked !== 'string' || !picked) return
    const info = await resolveDownloadDir(picked)
    if (!info) return
    await downloadEntriesTo(entries, info.path)
    remoteSelected.value = new Set()
    toast(`已开始下载到 ${shortLocal(info.path)}`, 'info', 2200)
  } catch (e) {
    toast(String(e), 'warn', 2400)
  }
}

/** 把本机绝对路径显示成 ~ 短形式（顶栏空间有限，全路径放不下）；兼容 Windows 反斜杠 */
function shortLocal(path: string): string {
  const home = normPath(localHome.value)
  const p = normPath(path)
  if (!home) return p
  if (p === home) return '~'
  return p.startsWith(home + '/') ? '~' + p.slice(home.length) : p
}

/** 更换下载保存目录：本机栏隐藏时，这是唯一能指定落点的地方；同时写回设置持久化。
 *  走系统目录面板而不是手输路径——写错一个字母，文件就静默落到别处。 */
async function pickDownloadDir() {
  if (!isTauri) { toast('浏览器模式下无法选择本机目录', 'warn'); return }
  try {
    const picked = await open({ directory: true, title: '选择下载保存目录', defaultPath: localPath.value })
    if (typeof picked !== 'string' || !picked) return
    const info = await resolveDownloadDir(picked)
    if (!info) return
    if (info.home) localHome.value = info.home
    await loadLocal(info.path)
    savedSettings.sftpDownloadDir = picked
    persistSettings()
    toast(`下载将保存到 ${shortLocal(info.path)}`, 'info', 2200)
  } catch (e) {
    toast(String(e), 'warn', 2400)
  }
}

/** 本机栏内导航：localPath 就是下载落点，导航到别的目录等同自定义下载目录，写回设置 */
function navigateLocal(path: string) {
  void loadLocal(path)
  if (isTauri && normPath(path) !== normPath(savedSettings.sftpDownloadDir)) {
    savedSettings.sftpDownloadDir = path
    persistSettings()
  }
}

/* ---- 拖拽上传：从访达/资源管理器把文件或文件夹拖进窗口 → 上传到当前远端目录 ---- */

/** 后端 local_walk 返回结构（camelCase）：rel 恒用 / 连接，可直接拼到远端目录之后 */
interface LocalWalkResult {
  root: string
  name: string
  isDir: boolean
  files: Array<{ rel: string; abs: string; size: number }>
  /** 根之下各级目录的相对路径（含空目录，不含根本身）：远端据此复刻整棵骨架 */
  dirs: string[]
}

const dropHint = ref(false)
const sftpMainEl = ref<HTMLElement | null>(null)
let dropStop: (() => void) | null = null

/** 「拖入即上传」的目标区域只有文件栏主体：未连接时把 zone 收成 null，
 *  于是拖拽既不会亮提示也不会建任务；落在 AI 聊天附件区则各有各的 zone，互不误伤。 */
function dropZone(): HTMLElement | null {
  if (!connected.value || !activeSession.value?.backendId) return null
  return sftpMainEl.value
}

function baseNameOf(path: string): string {
  return path.split('/').pop() || path
}

/** 把一批本地绝对路径（文件/文件夹混合）铺成上传任务：目录整棵递归、
 *  远端在当前目录下复刻同名目录（含空子目录），文件直接落在当前目录。
 *  每个拖入项一次 sftp_mkdir_all 建好骨架——300 个文件的文件夹不会退化成
 *  300 次「逐级推导父目录 + 逐个 stat」；失败也只作废这一项，其余照常排队。
 *  拖拽上传与本地栏选中目录点「上传」共用这一条路径。 */
async function uploadLocalPaths(absPaths: string[]) {
  const backendId = activeSession.value?.backendId
  if (!backendId) { toast('请先建立 SSH 连接', 'warn'); return }
  const base = remotePath.value
  let enqueued = 0
  let blocked = 0
  let emptyDirs = 0
  let bytes = 0
  const failed: string[] = []
  // 先枚举再入队：批次号覆盖整批，规模提示要先知道总量
  const plan: { name: string; size: number; localPath: string; remotePath: string }[] = []
  for (const p of absPaths) {
    let walk: LocalWalkResult
    try {
      // 目录整棵交给后端枚举：软链与非普通文件在那里统一跳过，前端不必再判一遍
      walk = await invoke<LocalWalkResult>('local_walk', { root: p })
    } catch (e) {
      failed.push(`${baseNameOf(p)}：${String(e)}`)
      continue
    }
    // 拖入目录 → 在远端当前目录下复刻一层同名目录；拖入文件 → 直接落在当前目录
    const dstRoot = walk.isDir ? joinPath(base, walk.name) : base
    const keep = walk.files.filter(f => {
      if (!isBlacklistedName(baseNameOf(f.rel))) return true
      blocked++
      reportLog('info', SFTP_TRANSFER_BLOCKED, '上传命中黑名单，未创建任务', {
        name: f.rel, size: f.size, dir: 'up', reason: 'blacklist', from: f.abs,
      })
      return false
    })
    if (walk.isDir) {
      try {
        await invokeSftpWrite('sftp_mkdir_all', {
          paths: [dstRoot, ...walk.dirs.map(d => joinPath(dstRoot, d))],
        }, backendId, '新建文件夹', dstRoot)
      } catch (e) {
        failed.push(`${walk.name}：${errText(e)}`)
        continue
      }
      if (!keep.length) emptyDirs++
    }
    for (const f of keep) {
      plan.push({
        name: walk.isDir ? `${walk.name}/${f.rel}` : f.rel,
        size: f.size,
        localPath: f.abs,
        remotePath: joinPath(dstRoot, f.rel),
      })
      bytes += f.size
    }
  }
  if (plan.length) {
    const label = `上传文件夹 ${absPaths.length > 1 ? `${absPaths.length} 项` : baseNameOf(absPaths[0] ?? '')}`
    const batchId = registerBatch(label, plan.length)
    for (const f of plan) {
      startTask('up', f.name, f.size, {
        localPath: f.localPath,
        remotePath: f.remotePath,
        batchId,
      })
      enqueued++
    }
  }
  const parts: string[] = []
  if (enqueued) parts.push(`${enqueued} 个文件`)
  if (emptyDirs) parts.push(`${emptyDirs} 个空目录`)
  if (bytes) parts.push(fmtSize(bytes))
  if (parts.length) toast(`上传：${parts.join(' + ')} → ${base}`, 'ok', 2600)
  // 大批量：提示耗时较长 + 一键取消入口
  if (plan.length >= BATCH_BIG_FILES) {
    toast(
      `已排队 ${plan.length} 个文件（${fmtSize(bytes)}），耗时较长；可在「传输记录」里一键取消`,
      'info', 5200,
    )
  }
  if (blocked) toast(`${blocked} 个文件命中上传黑名单，未创建任务`, 'info', 2200)
  if (failed.length) {
    toast(`${failed.length} 项未能加入队列：${failed[0]}`, 'warn', 3200)
    reportLog('warn', SFTP_TRANSFER_FAILED, '拖拽上传准备失败', {
      name: baseNameOf(absPaths[0] ?? ''), err: failed.join(' | '), transferred: 0, total: 0,
    })
  }
}

/** 后端 sftp_walk 返回结构（camelCase，与 LocalWalkResult 同构） */
interface RemoteWalkResult {
  root: string
  name: string
  isDir: boolean
  files: Array<{ rel: string; abs: string; size: number }>
  dirs: string[]
}

/** 把一批远端绝对路径（文件/文件夹混合）铺成下载任务：目录整棵递归、
 *  本地在当前目录下复刻同名目录（含空子目录），文件直接落在当前目录。
 *  与 uploadLocalPaths 对称：枚举交给后端，一轮 IPC 拿到整棵清单，
 *  本地先建好骨架再逐文件入队——失败只作废这一项，其余照常排队。 */
async function downloadRemotePaths(
  remotePaths: string[],
  opts?: { base?: string; taken?: Set<string> },
) {
  const backendId = activeSession.value?.backendId
  if (!backendId) { toast('请先建立 SSH 连接', 'warn'); return }
  const base = opts?.base ?? localPath.value
  const taken = opts?.taken ?? await downloadTakenNames(base)
  let enqueued = 0
  let emptyDirs = 0
  let bytes = 0
  let filtered = 0
  const failed: string[] = []
  // 先枚举全部目录树再入队：批次号要覆盖整批任务，规模提示也要先知道总量
  const plan: { name: string; size: number; localPath: string; remotePath: string }[] = []
  for (const p of remotePaths) {
    let walk: RemoteWalkResult
    try {
      // 软链与设备/管道/套接字在后端统一跳过：跟随链接可能成环，特殊文件读不完
      walk = await invoke<RemoteWalkResult>('sftp_walk', { sessionId: backendId, root: p })
    } catch (e) {
      failed.push(`${baseNameOf(p)}：${String(e)}`)
      continue
    }
    // 下载过滤：命中的文件跳过；若目录原本有文件但全部被过滤，则不创建空目录骨架
    const keep = walk.files.filter(f => {
      if (!isDownloadFilteredName(baseNameOf(f.rel))) return true
      filtered++
      reportLog('info', SFTP_TRANSFER_BLOCKED, '下载命中过滤规则，未创建任务', {
        name: f.rel, size: f.size, dir: 'down', reason: 'download_filter', from: f.abs,
      })
      return false
    })
    if (!keep.length && walk.files.length) continue
    // 落点已有同名文件夹（含在飞任务预留）时整棵改名为「name (1)」，
    // 避免新旧内容混在同一目录；根目录新建，下面的文件自然也不会撞名
    const localName = pickDownloadName(taken, walk.name)
    const dstRoot = walk.isDir ? joinPath(base, localName) : base
    if (walk.isDir) {
      try {
        await invoke('local_mkdir_all', {
          paths: [dstRoot, ...walk.dirs.map(d => joinPath(dstRoot, d))],
        })
      } catch (e) {
        failed.push(`${walk.name}：${String(e)}`)
        continue
      }
      if (!keep.length) emptyDirs++
    }
    for (const f of keep) {
      plan.push({
        name: walk.isDir ? `${localName}/${f.rel}` : localName,
        size: f.size,
        localPath: walk.isDir ? joinPath(dstRoot, f.rel) : joinPath(dstRoot, localName),
        remotePath: f.abs,
      })
      bytes += f.size
    }
  }
  if (!plan.length) {
    if (filtered) toast(`${filtered} 个文件命中下载过滤规则，未创建任务`, 'info', 2200)
    if (failed.length) {
      toast(`${failed.length} 项未能加入队列：${failed[0]}`, 'warn', 3200)
      reportLog('warn', SFTP_TRANSFER_FAILED, '目录下载准备失败', {
        name: baseNameOf(remotePaths[0] ?? ''), err: failed.join(' | '), transferred: 0, total: 0,
      })
    }
    return
  }
  const label = `下载文件夹 ${remotePaths.length > 1 ? `${remotePaths.length} 项` : baseNameOf(remotePaths[0] ?? '')}`
  const batchId = registerBatch(label, plan.length)
  for (const f of plan) {
    startTask('down', f.name, f.size, {
      localPath: f.localPath,
      remotePath: f.remotePath,
      batchId,
    })
    enqueued++
  }
  const parts: string[] = []
  if (enqueued) parts.push(`${enqueued} 个文件`)
  if (emptyDirs) parts.push(`${emptyDirs} 个空目录`)
  if (bytes) parts.push(fmtSize(bytes))
  if (parts.length) toast(`下载：${parts.join(' + ')} → ${shortLocal(base)}`, 'ok', 2600)
  // 大批量要能预期耗时并知道怎么中断：明确给出「传输记录 → 全部取消」的入口
  if (plan.length >= BATCH_BIG_FILES) {
    toast(
      `已排队 ${plan.length} 个文件（${fmtSize(bytes)}），耗时较长；可在「传输记录」里一键取消`,
      'info', 5200,
    )
  }
  if (filtered) toast(`${filtered} 个文件命中下载过滤规则，未创建任务`, 'info', 2200)
  if (failed.length) {
    toast(`${failed.length} 项未能加入队列：${failed[0]}`, 'warn', 3200)
    reportLog('warn', SFTP_TRANSFER_FAILED, '目录下载准备失败', {
      name: baseNameOf(remotePaths[0] ?? ''), err: failed.join(' | '), transferred: 0, total: 0,
    })
  }
}

/* ---- 外部编辑器协同：远端文件 → 本机临时副本 → 编辑器保存 → 自动回写 ---- */


/** local_files_meta 返回（camelCase，与传入 paths 一一对应，缺失项 exists=false） */
interface LocalFileMeta { exists: boolean; size: number; mtimeMs: number }
/** sftp_stat 返回 */
interface RemoteStat { exists: boolean; isDir: boolean; size: number; mtimeMs: number }

interface EditWatch {
  /** 副本所属会话（后端 SSH id）：会话关掉就停止跟踪，不再拿旧 id 去 stat/回写 */
  sessionId: string
  name: string
  remotePath: string
  tempPath: string
  /** 打开副本时的远端基线：回写前拿它比对，变了就说明别人在我们之后动过这个文件 */
  baseSize: number
  baseMtimeMs: number
  /** 上一轮轮询看到的本地状态：变了就当成一次「保存」 */
  lastSize: number
  lastMtimeMs: number
  /** 回写前置阶段（稳定性复检 / stat / 弹窗裁决）进行中 */
  busy: boolean
  /** 连续回写失败次数：到上限停止跟踪，避免断线期间每轮弹一次失败提示 */
  failCount: number
}

const editWatches = ref<EditWatch[]>([])
let editTimer: ReturnType<typeof setInterval> | null = null
/** 本地副本轮询间隔：编辑器保存后最多延迟这么久才开始回写 */
const EDIT_POLL_MS = 1200
/** 检测到变化后再复核一次：编辑器可能先写半截再改名，稳定了才传 */
const EDIT_SETTLE_MS = 400
const EDIT_MAX_FAIL = 3

/** 会话 id / 路径片段做目录名时，':' 这类字符不宜出现，统一替换 */
function safeSegment(s: string) {
  return s.replace(/[^A-Za-z0-9._-]/g, '_')
}

/** FNV-1a 32 位 → 8 位 hex：每个远端目录映射到一个固定的本月子目录。
 *  副本保留原文件名（编辑器按后缀选语法高亮），不同目录的同名文件靠这层分开 */
function fnv1a32(s: string): string {
  let h = 0x811c9dc5
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }
  return h.toString(16).padStart(8, '0')
}

/** 该副本是否还有未终结的传输任务：防止同一文件重复入队回写（暂停/重试期间也算） */
function hasLiveTaskFor(path: string): boolean {
  return transfers.value.some(t =>
    t.localPath === path
    && (t.status === 'pending' || t.status === 'running' || t.status === 'paused'))
}

function startEditPoll() {
  if (editTimer || !editWatches.value.length) return
  editTimer = setInterval(() => { void pollEditWatches() }, EDIT_POLL_MS)
}

/** 没有副本可看了就把定时器归还：空闲时不为编辑跟踪付出任何轮询 */
function stopEditPollIfIdle() {
  if (!editWatches.value.length && editTimer) {
    clearInterval(editTimer)
    editTimer = null
  }
}

/** 单个本地文件的元数据：读不到一律按「不存在」处理，调用方据此决定重建副本 */
async function localMetaOf(path: string): Promise<LocalFileMeta> {
  try {
    const metas = await invoke<LocalFileMeta[]>('local_files_meta', { paths: [path] })
    return metas[0] ?? { exists: false, size: 0, mtimeMs: 0 }
  } catch {
    return { exists: false, size: 0, mtimeMs: 0 }
  }
}

/** 再次打开同一个远端文件前，先跟远端对一次账：手上这份副本还是不是该显示的内容。
 *  返回 `reuse` = 直接交给编辑器；`reload` = 必须按远端当前内容重新取回。
 *
 *  分水岭是「副本干不干净」：lastSize/lastMtimeMs 是上一轮轮询确认过的本地状态，
 *  与它不同就说明编辑器里有还没回写出去的保存。干净才允许被远端内容覆盖；
 *  不干净时先回写（远端也改过就照旧弹窗裁决），宁可让本机版本落地，也不静默丢弃。 */
async function reconcileEditCopy(w: EditWatch): Promise<'reuse' | 'reload'> {
  const meta = await localMetaOf(w.tempPath)
  // 副本被临时目录清理或用户删了：必须重建，否则编辑器拿空文件开场、一保存就把远端清空
  if (!meta.exists) return 'reload'
  // 正在回写：副本此刻就是上传源，别在这期间替换它
  if (w.busy || hasLiveTaskFor(w.tempPath)) return 'reuse'
  // failCount > 0 说明这份副本上有一次「存了但没传成」的改动，远端还没跟上
  const dirty = w.failCount > 0
    || meta.mtimeMs !== w.lastMtimeMs || meta.size !== w.lastSize
  let remote: RemoteStat
  try {
    remote = await invoke<RemoteStat>('sftp_stat', { sessionId: w.sessionId, path: w.remotePath })
  } catch {
    // 连不上远端：维持现状，不拿推断去覆盖任何一侧
    return 'reuse'
  }
  const changed = !remote.exists || remote.mtimeMs !== w.baseMtimeMs || remote.size !== w.baseSize
  if (changed && dirty) {
    // 两头都动过：本机这份更可能是用户刚保存的，交回正常回写流程（冲突会弹窗裁决）
    w.lastMtimeMs = meta.mtimeMs
    w.lastSize = meta.size
    void syncEditWatch(w)
    return 'reuse'
  }
  if (changed) return 'reload'
  if (dirty) {
    // 远端没动、副本里有上一轮没来得及回写的保存：打开前补一次，不必等下一轮轮询
    w.lastMtimeMs = meta.mtimeMs
    w.lastSize = meta.size
    void syncEditWatch(w)
  }
  return 'reuse'
}

/** 一批远端文件用本机编辑器打开（右键「用编辑器打开」，支持多选批量）。
 *  每个文件取回一份临时副本并记下远端基线，之后由轮询发现编辑器保存、自动回写。
 *  已在跟踪中的文件不再无脑复用/重取，而是先 [`reconcileEditCopy`] 对账：
 *  否则会把上次那份副本（或远端旧内容）端出来，看着像「保存没生效」。 */
async function openInEditor(entries: FsEntry[]) {
  const backendId = activeSession.value?.backendId
  if (!backendId) { toast('请先建立 SSH 连接', 'warn'); return }
  if (!isTauri) { toast('浏览器模式下无法调用本机编辑器', 'warn'); return }
  const files = entries.filter(e => e.type !== 'dir')
  if (!files.length) { toast('只能编辑文件，目录请先双击进入', 'warn'); return }

  let root = ''
  try {
    const tmp = await tempDir()
    root = `${tmp.replace(/[\\/]+$/, '')}/rhost-edit/${safeSegment(backendId)}`
  } catch (e) {
    toast(`无法定位临时目录：${e}`, 'warn', 2600)
    return
  }

  const opened: string[] = []
  const fresh: EditWatch[] = []
  /** 远端已更新 / 副本被清理：同一路径重新取回，沿用原跟踪项 */
  const reloaded: EditWatch[] = []
  /** 被覆盖掉的「无跟踪遗留副本」份数（已备份为 .rhost-prev） */
  let backedUp = 0
  const failed: string[] = []
  for (const f of files) {
    const remote = joinPath(remotePath.value, f.name)
    const existing = editWatches.value.find(w => w.sessionId === backendId && w.remotePath === remote)
    // 同一远端目录共用一个子目录：编辑器里「打开文件夹」时能看到兄弟文件
    const local = existing?.tempPath ?? `${root}/${fnv1a32(parentPath(remote))}/${f.name}`
    if (existing) {
      // 重新取回走原路径：编辑器里还是同一个标签页，不会多出一个同名新标签
      if ((await reconcileEditCopy(existing)) === 'reuse') { opened.push(local); continue }
      reportLog('info', SFTP_EDIT_OPEN, '远端已变化，重新取回副本', {
        name: f.name, remote, temp: local,
      })
    } else if ((await localMetaOf(local)).exists) {
      // 没有跟踪项却已有同名副本：上次运行/回写中断留下的（临时目录不会自己清）。
      // 里面可能装着没回写成的改动，先留一份 .rhost-prev 再覆盖，不静默丢弃
      try {
        await invoke('local_copy', { src: local, dst: `${local}.rhost-prev` })
        backedUp++
      } catch (e) {
        reportLog('warn', SFTP_EDIT_OPEN, '遗留副本备份失败', { temp: local, err: String(e) })
      }
    }
    try {
      const size = await invoke<number>('sftp_fetch', {
        sessionId: backendId, remotePath: remote, localPath: local,
      })
      const st = await invoke<RemoteStat>('sftp_stat', { sessionId: backendId, path: remote })
      if (existing) {
        existing.baseSize = st.size
        existing.baseMtimeMs = st.mtimeMs
        existing.failCount = 0
        existing.busy = false
        existing.lastSize = size
        existing.lastMtimeMs = 0
        reloaded.push(existing)
      } else {
        fresh.push({
          sessionId: backendId, name: f.name, remotePath: remote, tempPath: local,
          baseSize: st.size, baseMtimeMs: st.mtimeMs,
          // 本地基线先占位成副本自身，落盘真实状态在取回完成后一次性补齐
          lastSize: size, lastMtimeMs: 0, busy: false, failCount: 0,
        })
      }
      opened.push(local)
    } catch (e) {
      // 取回失败时副本可能已被截断：撤销跟踪，别拿半截文件当回写源
      if (existing) stopTrackingEdit(existing, '重新取回副本失败')
      failed.push(`${f.name}：${String(e)}`)
      reportLog('error', SFTP_EDIT_OPEN, '编辑器打开失败（取回副本）', {
        name: f.name, remote, err: String(e),
      })
    }
  }
  if (!opened.length) {
    toast(`打开编辑器失败：${failed[0] ?? '无可编辑文件'}`, 'warn', 3200)
    return
  }

  // 记下副本刚落盘时的状态作为「还没保存」基线，否则第一轮轮询就把刚取回的文件当成改动回写
  const touched = [...reloaded, ...fresh]
  try {
    const metas = await invoke<LocalFileMeta[]>('local_files_meta', {
      paths: touched.map(w => w.tempPath),
    })
    touched.forEach((w, i) => {
      const m = metas[i]
      if (!m || !m.exists) return
      w.lastMtimeMs = m.mtimeMs
      w.lastSize = m.size
    })
  } catch (e) {
    toast(`读取副本状态失败：${e}`, 'warn', 2600)
    return
  }
  editWatches.value = [...editWatches.value, ...fresh]

  let editor = ''
  try {
    editor = await invoke<string>('open_in_editor', {
      paths: opened,
      command: String(savedSettings.sftpEditorCommand ?? '').trim() || null,
    })
  } catch (e) {
    // 编辑器没起来：这些副本没人会保存，撤掉跟踪，免得留下永远不回写的轮询
    // （按 tempPath 比对：ref 数组取出的元素是响应式代理，与 fresh 里的原始对象不是同一个引用）
    const mine = new Set(fresh.map(w => w.tempPath))
    editWatches.value = editWatches.value.filter(w => !mine.has(w.tempPath))
    stopEditPollIfIdle()
    toast(`拉起编辑器失败：${e}`, 'err', 3200)
    return
  }
  for (const w of fresh) {
    reportLog('info', SFTP_EDIT_OPEN, '编辑器打开远端文件', {
      name: w.name, remote: w.remotePath, temp: w.tempPath, size: w.lastSize, editor,
    })
  }
  startEditPoll()
  const suffix = failed.length ? `，${failed.length} 个未能打开` : ''
  toast(`已在 ${editor} 打开 ${opened.length} 个文件${suffix}：保存后自动回写远端`, 'ok', 2800)
  if (failed.length) toast(`打开失败：${failed[0]}`, 'warn', 3200)
  if (backedUp) {
    toast(`${backedUp} 个本机遗留副本已备份为 .rhost-prev，当前显示远端内容`, 'info', 3200)
  }
}

/** 本机文件直接交给编辑器：就是本地路径，无需临时副本，也不存在回写跟踪 */
async function openLocalInEditor(entries: FsEntry[]) {
  const files = entries.filter(e => e.type !== 'dir')
  if (!files.length) return
  if (!isTauri) { toast('浏览器模式下无法调用本机编辑器', 'warn'); return }
  const paths = files.map(f => joinPath(localPath.value, f.name))
  try {
    const editor = await invoke<string>('open_in_editor', {
      paths,
      command: String(savedSettings.sftpEditorCommand ?? '').trim() || null,
    })
    for (const p of paths) {
      reportLog('info', SFTP_EDIT_OPEN, '编辑器打开本机文件', { side: 'local', path: p, editor })
    }
    toast(`已在 ${editor} 打开 ${paths.length} 个文件`, 'ok', 2200)
  } catch (e) {
    toast(`拉起编辑器失败：${e}`, 'err', 3200)
  }
}

/** 双击/菜单/⌘↵ 的统一入口：本机文件直接编辑，远端文件先取副本再跟踪回写 */
function openEntriesInEditor(side: Side, entries: FsEntry[]) {
  if (!entries.length) return
  if (side === 'local') void openLocalInEditor(entries)
  else void openInEditor(entries)
}

/** 一轮轮询：只问本地状态（一次 IPC 覆盖全部副本），变了的那份进入回写裁决。 */
async function pollEditWatches() {
  if (!editWatches.value.length) { stopEditPollIfIdle(); return }
  // 会话已关闭 / 重连换过后端 id：副本与远端不再对应，停止跟踪（临时文件保留，用户仍可手动上传）
  const known = new Set(sessions.value.map(s => s.backendId).filter((x): x is string => !!x))
  const online = new Set(
    sessions.value.filter(s => s.state === 'online' && s.backendId).map(s => s.backendId!),
  )
  const dropped = editWatches.value.filter(w => !known.has(w.sessionId))
  if (dropped.length) {
    editWatches.value = editWatches.value.filter(w => known.has(w.sessionId))
    stopEditPollIfIdle()
    toast(`${dropped.length} 个文件的编辑回写已停止（会话不可用）`, 'info', 2400)
  }
  // 连接不可用（重连中/已离线）时先不动：等它回来，而不是把失败计到副本头上
  const idle = editWatches.value.filter(w =>
    online.has(w.sessionId) && !w.busy && !hasLiveTaskFor(w.tempPath))
  if (!idle.length) return
  let metas: LocalFileMeta[]
  try {
    metas = await invoke<LocalFileMeta[]>('local_files_meta', { paths: idle.map(w => w.tempPath) })
  } catch { return }
  for (let i = 0; i < idle.length; i++) {
    const w = idle[i]!
    const m = metas[i]
    if (!m || !m.exists) continue
    if (m.mtimeMs === w.lastMtimeMs && m.size === w.lastSize) continue
    w.lastMtimeMs = m.mtimeMs
    w.lastSize = m.size
    void syncEditWatch(w)
  }
}

/** 窗口回到前台时立刻补一轮轮询：编辑器挡住 rhost 时 WebView 会节流定时器
 *  （Windows 上尤其明显），保存要等回前台才被看见，这里把这段延迟抹掉 */
function onEditWake() {
  if (document.visibilityState === 'hidden') return
  if (editWatches.value.length) void pollEditWatches()
}

/** 单个副本的回写：复核稳定性 → 比对远端基线 →（必要时）弹窗裁决 → 入队上传 */
async function syncEditWatch(w: EditWatch) {
  w.busy = true
  let handedOff = false
  try {
    await new Promise(r => setTimeout(r, EDIT_SETTLE_MS))
    const check = await invoke<LocalFileMeta[]>('local_files_meta', { paths: [w.tempPath] })
    const now = check[0]
    if (!now || !now.exists) return
    // 还在被写（mtime/size 又动了）：这轮放弃，但**不更新基线**——下一轮仍把它当成一次新改动重新复核，
    // 否则会漏掉这次保存（基线追上了写入中的状态，之后再没有「变化」可言）
    if (now.mtimeMs !== w.lastMtimeMs || now.size !== w.lastSize) return
    const remote = await invoke<RemoteStat>('sftp_stat', { sessionId: w.sessionId, path: w.remotePath })
    if (!remote.exists || remote.mtimeMs !== w.baseMtimeMs || remote.size !== w.baseSize) {
      const gone = !remote.exists
      const ok = await confirmDialog(
        gone
          ? `远端文件已被删除：${w.name}。回写会按本机副本重新创建它；放弃回写则保持远端不存在（副本在 ${w.tempPath}）。`
          : `远端文件在你编辑期间已被改动：${w.name}（远端 ${fmtSize(remote.size)}，打开时 ${fmtSize(w.baseSize)}）。回写会用本机副本覆盖远端版本，对方的改动可能丢失；放弃回写则保留远端现状（副本在 ${w.tempPath}）。`,
        gone ? '远端文件已删除' : '远端文件已变化',
        { confirmText: '仍然覆盖', cancelText: '放弃回写' },
      )
      reportLog('warn', SFTP_EDIT_CONFLICT, '远端已变化，等待用户裁决', {
        name: w.name, remote: w.remotePath,
        base_mtime_ms: w.baseMtimeMs, now_mtime_ms: remote.mtimeMs,
        base_size: w.baseSize, now_size: remote.size,
        decision: ok ? 'overwrite' : 'keep-remote',
      })
      if (!ok) {
        // 以远端现状重新取基线：同一次改动不再重复弹窗，下一次保存才再问
        w.baseMtimeMs = remote.mtimeMs
        w.baseSize = remote.size
        toast(`已放弃回写：${w.name}`, 'info', 2400)
        return
      }
    }
    handedOff = writeBackEdit(w, now.size)
  } catch (e) {
    w.failCount++
    const msg = String(e)
    reportLog('error', SFTP_EDIT_SYNC, `编辑回写失败（第 ${w.failCount} 次）`, {
      name: w.name, remote: w.remotePath, err: msg,
    })
    if (w.failCount >= EDIT_MAX_FAIL) {
      stopTrackingEdit(w, `连续 ${w.failCount} 次失败`)
      toast(`停止回写：${w.name}（${msg}）`, 'warn', 3200)
    } else {
      toast(`回写失败：${w.name}（${msg}）`, 'warn', 2800)
    }
  } finally {
    if (!handedOff) w.busy = false
  }
}

/** 回写走正常上传队列：强制覆盖（副本就是要落回原文件）、任务名带「回写」前缀便于辨认。
 *  返回值表示任务已入队（busy 交给 onSettled 归还）。 */
function writeBackEdit(w: EditWatch, size: number): boolean {
  const startAt = Date.now()
  startTask('up', `回写 ${w.name}`, size, {
    localPath: w.tempPath,
    remotePath: w.remotePath,
    ownerId: w.sessionId,
    forceOverwrite: true,
    onSettled: (ok) => {
      w.busy = false
      if (!ok) return
      w.failCount = 0
      reportLog('info', SFTP_EDIT_SYNC, '编辑保存已回写', {
        name: w.name, remote: w.remotePath, size, elapsed_ms: Date.now() - startAt,
      })
      toast(`已回写：${w.name}`, 'ok', 1600)
      // 我们自己这次写入同样会改动远端 mtime/size：重新取基线，否则下一次保存会把它当成别人的改动
      void rebaseRemote(w)
    },
  })
  return true
}

async function rebaseRemote(w: EditWatch) {
  try {
    const st = await invoke<RemoteStat>('sftp_stat', { sessionId: w.sessionId, path: w.remotePath })
    w.baseMtimeMs = st.mtimeMs
    w.baseSize = st.size
  } catch {
    // 取不到就保留旧基线：代价是下次保存多问一次，不会变成静默覆盖
  }
}

/** 撤掉一个副本的跟踪（失败到上限时调用）：编辑器里未保存的内容仍在临时文件里 */
function stopTrackingEdit(w: EditWatch, reason: string) {
  editWatches.value = editWatches.value.filter(x => x.tempPath !== w.tempPath)
  reportLog('warn', SFTP_EDIT_SYNC, `编辑回写已停止（${reason}）`, {
    name: w.name, remote: w.remotePath, temp: w.tempPath,
  })
  stopEditPollIfIdle()
}

/* ---- 文件管理操作（右键菜单与快捷键共用同一套业务函数） ---- */

/* ---- 批量删除进度（多项或耗时较久时浮在文件区左下角） ---- */

interface DelJob {
  total: number
  /** 已删完的项数；正在删的那项不计入，所以进度条随每项完成跳一格 */
  done: number
  /** 正在删的名字，浮层里显示，删目录时不至于看不出在干什么 */
  current: string
}

const delJob = ref<DelJob | null>(null)
/** 250ms 内删完的单项不弹浮层，避免闪一下 */
const delVisible = ref(false)
/** 已点「停止」：当前项删完就收手 */
const delStopping = ref(false)
let delCancelled = false
let delShowTimer: ReturnType<typeof setTimeout> | null = null

const delPct = computed(() => {
  const j = delJob.value
  return j && j.total ? Math.min(100, Math.round((j.done / j.total) * 100)) : 0
})

function stopDelete() {
  if (!delJob.value || delCancelled) return
  delCancelled = true
  delStopping.value = true
}

function endDeleteJob() {
  if (delShowTimer) {
    clearTimeout(delShowTimer)
    delShowTimer = null
  }
  delVisible.value = false
  delStopping.value = false
  delCancelled = false
  delJob.value = null
}

/** 弹窗里列名字用：最多列 4 个，其余折成「等 N 项」 */
function namePreview(items: { name: string }[], max = 4) {
  const head = items.slice(0, max).map(i => i.name).join('、')
  return items.length > max ? `${head} 等 ${items.length} 项` : head
}

/** 删除前的二次确认：删远端/本机都不可撤销、也不进回收站，删目录还会连带内容 */
async function confirmDelete(side: Side, targets: FsEntry[]) {
  const where = side === 'local' ? '本机' : '远端'
  const dirs = targets.filter(t => t.type === 'dir').length
  const single = targets.length === 1 ? targets[0] : null
  let title = `删除 ${targets.length} 项`
  let what: string
  if (single) {
    title = single.type === 'dir' ? '删除文件夹' : '删除文件'
    what = single.type === 'dir'
      ? `文件夹「${single.name}」及其中的全部内容`
      : `「${single.name}」`
  } else {
    what = dirs
      ? `${targets.length} 项（其中 ${dirs} 个文件夹会连同内部内容一并删除）`
      : `${targets.length} 项`
  }
  const head = single
    ? `将从${where}永久删除${what}。`
    : `将从${where}永久删除${what}：\n${namePreview(targets)}`
  return confirmDialog(
    `${head}\n此操作不可撤销，也不会进入回收站。`,
    title,
    { confirmText: '删除', danger: true },
  )
}

/**
 * 删除目标：先二次确认，再逐项直接删除 → 刷新；软链只删链接本身（后端保证）。
 * 进度按「项」累计（远端删目录是后端一次递归，无法拆到文件级），因此多项删除时给进度条，
 * 单项删除只在超过 250ms 时露面；中途可「停止」，已删的保留，未删的继续留在列表与选中态里。
 */
async function deleteTargets(side: Side, targets: FsEntry[]) {
  if (!targets.length) return
  if (delJob.value) {
    toast('正在删除上一批，请稍候', 'info', 1600)
    return
  }
  if (!(await confirmDelete(side, targets))) return
  // 确认期间可能又起了别的删除（Enter 连按 / 另一侧同时删），再挡一次
  if (delJob.value) return
  delJob.value = { total: targets.length, done: 0, current: targets[0].name }
  delShowTimer = setTimeout(() => {
    delShowTimer = null
    delVisible.value = true
  }, 250)

  let done = 0
  let failure: { name: string; message: string } | null = null
  try {
    for (const t of targets) {
      if (delCancelled) break
      delJob.value.current = t.name
      try {
        await invokeSide(side, 'remove', { path: joinPath(sidePath(side), t.name) })
      } catch (e) {
        failure = { name: t.name, message: errText(e) }
        break
      }
      done += 1
      delJob.value.done = done
    }
  } catch (e) {
    // 逐项删除的失败已在循环内收口，这里兜住意外异常（如路径拼接），避免误报「已删除 0 项」
    failure ??= { name: targets[done]?.name ?? '所选条目', message: errText(e) }
  } finally {
    const total = targets.length
    const stopped = delCancelled && !failure && done < total
    endDeleteJob()

    // 只摘掉真正删掉的项，停止/失败后剩下的仍留在选中态，方便接着处理
    const sel = sideSel(side).value
    for (const t of targets.slice(0, done)) sel.delete(t.name)
    sideSel(side).value = new Set(sel)

    const sideLabel = side === 'local' ? '本地' : '远程'
    if (failure) {
      reportLog('error', SFTP_MANAGE_REMOVE, `删除失败：${failure.name}`, {
        side: sideLabel, name: failure.name, deleted: done, err: failure.message,
      })
      toast(`删除「${failure.name}」失败：${failure.message}`, 'warn')
    } else if (stopped) {
      reportLog('warn', SFTP_MANAGE_REMOVE, `删除已停止，完成 ${done} 项`, {
        side: sideLabel, deleted: done, skipped: total - done,
      })
      toast(`已停止：删除 ${done} 项，剩余 ${total - done} 项未删`, 'info', 2400)
    } else {
      reportLog('info', SFTP_MANAGE_REMOVE, `删除 ${done} 项`, { side: sideLabel, count: done })
      toast(`已删除 ${done} 项`, 'ok', 1800)
    }
    void refreshSide(side)
  }
}

/* ---- 修改权限（远端 chmod，FinalShell 形态对话框） ---- */
const permVisible = ref(false)
const permBusy = ref(false)
const permEntry = ref<FsEntry | null>(null)
/** 打开瞬间锁定绝对路径：弹窗期间远端 CWD 可能被终端同步改动 */
const permPath = ref('')
const permModalEntry = computed(() => {
  const e = permEntry.value
  return e ? { name: e.name, perm: e.perm, isDir: e.type === 'dir', isSymlink: e.isSymlink } : null
})
function fmtMode(mode: number) {
  return mode.toString(8).padStart(3, '0')
}
function openPermDialog(entry: FsEntry) {
  permEntry.value = entry
  permPath.value = joinPath(sidePath('remote'), entry.name)
  permVisible.value = true
}
/** 应用权限：失败也要刷新——递归改权限可能已落了一半，列表不能继续显示旧值 */
async function applyPerm(p: { mode: number; recursive: boolean; scope: 'all' | 'files' | 'dirs' }) {
  const backendId = activeSession.value?.backendId
  if (!backendId) {
    toast('未连接', 'warn')
    return
  }
  permBusy.value = true
  try {
    await invokeSftpWrite('sftp_set_perm', {
      path: permPath.value,
      mode: p.mode,
      recursive: p.recursive,
      scope: p.scope,
    }, backendId, '修改权限', permPath.value)
    reportLog('info', SFTP_MANAGE_CHMOD, `修改权限为 ${fmtMode(p.mode)}`, {
      path: permPath.value, mode: fmtMode(p.mode), recursive: p.recursive, scope: p.scope,
    })
    toast(`已修改 ${permEntry.value?.name ?? ''} 权限`, 'ok', 1800)
    permVisible.value = false
  } catch (e) {
    toast(`修改权限失败：${errText(e)}`, 'warn')
  } finally {
    permBusy.value = false
    void refreshSide('remote')
  }
}

/** 复制/剪切当前选择：记录复制瞬间源目录绝对路径与元数据，之后导航仍可粘贴 */
function copySelection(side: Side, mode: 'copy' | 'cut') {
  const entries = selectedEntries(side)
  if (!entries.length) return
  clipboard.value = {
    srcSide: side,
    base: sidePath(side),
    mode,
    items: entries.map(e => ({ name: e.name, isDir: e.type === 'dir', size: e.size })),
  }
  toast(mode === 'copy' ? `已复制 ${entries.length} 项` : `已剪切 ${entries.length} 项`, 'info')
}

/**
 * 粘贴：同侧 copy → 递归复制、cut → 重命名；跨侧 → 入传输队列
 * （跨侧 cut 传输成功后自动删除源文件）。目标重名不覆盖、不询问，
 * 自动分配 "原名 (n)" 的新名字。
 */
async function pasteTargets(side: Side) {
  const cb = clipboard.value
  if (!cb) return
  const dstDir = sidePath(side)
  interface Job { src: string; dst: string; name: string; isDir: boolean; size: number }
  const jobs: Job[] = []
  for (const it of cb.items) {
    const src = joinPath(cb.base, it.name)
    const dst = joinPath(dstDir, it.name)
    if (src === dst) continue
    jobs.push({ src, dst, name: it.name, isDir: it.isDir, size: it.size })
  }
  if (!jobs.length) { toast('源与目标位置相同', 'info'); return }

  /* 重名冲突：自动重命名（a.txt → a (1).txt），不覆盖任何已有项。
     used 记录本批已占用的新名字，防止多个 job 拿到同一候选 */
  const used = new Set<string>()
  for (const j of jobs) {
    if (used.has(j.name) || entryExists(side, j.name)) {
      const free = nextFreeName(side, j.name, used)
      j.name = free
      j.dst = joinPath(dstDir, free)
    }
    used.add(j.name)
  }

  if (cb.mode === 'cut') {
    const from = cb.srcSide === 'local' ? '本机' : '远端'
    const to = side === 'local' ? '本机' : '远端'
    const cross = cb.srcSide !== side
    const ok = await confirmDialog(
      cross
        ? `将把${from} ${jobs.length} 项移动到${to}「${dstDir}」：\n${namePreview(jobs)}\n传输成功后自动删除${from}源文件。`
        : `将把 ${jobs.length} 项移动到「${dstDir}」：\n${namePreview(jobs)}`,
      cross ? '移动（跨侧）' : '移动',
      { confirmText: '移动' },
    )
    if (!ok) return
  }

  if (cb.srcSide === side) {
    /* 同侧：纯远程/纯本地操作 */
    try {
      for (const j of jobs) {
        if (cb.mode === 'cut') await invokeSide(side, 'rename', { oldPath: j.src, newPath: j.dst })
        else await invokeSide(side, 'copy', { src: j.src, dst: j.dst })
      }
      toast(cb.mode === 'cut' ? '已移动' : '已粘贴', 'ok')
      if (cb.mode === 'cut') clipboard.value = null
      void refreshSide(side)
    } catch (e) {
      toast(`粘贴失败：${errText(e)}`, 'warn')
      void refreshSide(side)
    }
  } else {
    /* 跨侧：本质下载/上传，入现有串行传输队列 */
    const dir: 'up' | 'down' = side === 'remote' ? 'up' : 'down'
    for (const j of jobs) {
      if (j.isDir) { toast('暂不支持目录传输，请选择文件', 'warn'); continue }
      if (dir === 'up' && isBlacklistedName(j.name)) {
        reportLog('info', SFTP_TRANSFER_BLOCKED, '上传命中黑名单，未创建任务', {
          name: j.name, size: j.size, dir, reason: 'blacklist', from: j.src,
        })
        continue
      }
      if (dir === 'down' && isDownloadFilteredName(j.name)) {
        reportLog('info', SFTP_TRANSFER_BLOCKED, '下载命中过滤规则，未创建任务', {
          name: j.name, size: j.size, dir, reason: 'download_filter', from: j.src,
        })
        continue
      }
      const localAbs = dir === 'up' ? j.src : j.dst
      const remoteAbs = dir === 'up' ? j.dst : j.src
      startTask(dir, j.name, j.size, {
        localPath: localAbs,
        remotePath: remoteAbs,
        cutSrc: cb.mode === 'cut' ? j.src : undefined,
      })
    }
    if (cb.mode === 'cut') clipboard.value = null
  }
}

/* ---- 拖拽移动（同侧） ----
   把文件区的行 / 目录树节点拖到另一个目录行或树节点上，松手后确认，再把条目 rename 过去。
   只在同一侧生效：跨侧等于「传输 + 删源文件」，误拖一下就会删本机文件，因此跨侧不给落点，
   要做请走剪切/粘贴。

   用鼠标事件自己实现而不是 HTML5 拖放：Tauri 默认开着 dragDropEnabled（系统文件拖入上传靠它），
   而它接管了 Windows WebView2 的拖放处理器，HTML5 的 dragstart/drop 在 Win 上根本不会触发。
   自己算落点反而更可控：能画跟随光标的提示、能按 4px 阈值区分「点一下」与「拖」。 */
interface DragItem { name: string; isDir: boolean }
interface DragState { side: Side; base: string; items: DragItem[] }
/** 按下但还没超过阈值：超过才真正开始拖，否则就是一次普通点击 */
interface PressState extends DragState { x: number; y: number; treePath: string }

const dragState = ref<DragState | null>(null)
/** 悬停中的目标目录绝对路径：只用于给落点描边高亮 */
const dropPath = ref('')
/** 正在被拖的树节点（树行与列表行同名时不能只按名字判断） */
const draggingTreePath = ref('')
/** 跟随光标的提示（自己实现的拖拽没有系统拖影，不给提示看不出在拖） */
const dragGhost = ref<{ x: number; y: number; label: string } | null>(null)
/** 一次移动没走完之前不再接受新的拖动，避免同一批被搬两次 */
const movingBusy = ref(false)

let pressMove: PressState | null = null
/** 拖动刚结束时浏览器还会补一个 click，用它把这次 click 吞掉 */
let lastDragEnd = 0
const DRAG_THRESHOLD = 4

/** 路径比较口径：本地在 Windows 上可能是反斜杠、末尾可能带分隔符，先归一再比 */
function normPath(p: string) {
  return p.replace(/\\/g, '/').replace(/\/+$/, '') || '/'
}
/** child 就是 dir 或在其内部（把目录拖进自己/自己的子目录必须拦下） */
function pathWithin(child: string, dir: string) {
  const c = normPath(child)
  const d = normPath(dir)
  return c === d || c.startsWith(d === '/' ? '/' : `${d}/`)
}
function entryPath(side: Side, e: { name: string }) {
  return joinPath(sidePath(side), e.name)
}

function ghostLabel(items: DragItem[]) {
  const first = items[0]?.name ?? ''
  const head = first.length > 18 ? `${first.slice(0, 17)}…` : first
  return items.length > 1 ? `${head} 等 ${items.length} 项` : head
}

function armPress() {
  document.addEventListener('mousemove', onDragMouseMove)
  document.addEventListener('mouseup', onDragMouseUp)
  document.addEventListener('keydown', onDragKey)
  window.addEventListener('blur', onDragBlur)
}

/** 收尾：无论成功、取消还是失败，都从这里把拖拽状态与监听清干净 */
function endPress() {
  document.removeEventListener('mousemove', onDragMouseMove)
  document.removeEventListener('mouseup', onDragMouseUp)
  document.removeEventListener('keydown', onDragKey)
  window.removeEventListener('blur', onDragBlur)
  pressMove = null
  dragState.value = null
  dropPath.value = ''
  draggingTreePath.value = ''
  dragGhost.value = null
  document.body.classList.remove('dragging-files')
}

function beginDrag(p: PressState, ev: MouseEvent) {
  // 拖的是未选中行：先把它（这一批）选中，视觉上才跟得上。
  // 树节点不算选区，只让树行自己变淡，别去动右侧列表的选中态
  if (!p.treePath) {
    const sel = sideSel(p.side)
    if (!p.items.every(i => sel.value.has(i.name))) {
      sideSel(p.side).value = new Set(p.items.map(i => i.name))
    }
  }
  dragState.value = { side: p.side, base: p.base, items: p.items }
  draggingTreePath.value = p.treePath
  dragGhost.value = { x: ev.clientX, y: ev.clientY, label: ghostLabel(p.items) }
  document.body.classList.add('dragging-files')
}

/** 抓行：已多选的按整批拖，未选中的只拖这一行（不在这里改选区，交给 click 的既有逻辑） */
function onRowMouseDown(side: Side, e: FsEntry, ev: MouseEvent) {
  if (ev.button !== 0 || movingBusy.value || edit.value) return
  lastSide.value = side
  const picked = sideSel(side).value.has(e.name) ? selectedEntries(side) : [e]
  pressMove = {
    side,
    base: sidePath(side),
    items: picked.map(x => ({ name: x.name, isDir: x.type === 'dir' })),
    x: ev.clientX,
    y: ev.clientY,
    treePath: '',
  }
  armPress()
}

/** 抓目录树节点：一次一个目录，源目录取它的父目录 */
function onTreeMouseDown(r: TreeRow, ev: MouseEvent) {
  if (ev.button !== 0 || movingBusy.value || r.path === TREE_ROOT) return
  lastSide.value = 'remote'
  pressMove = {
    side: 'remote',
    base: parentPath(r.path),
    items: [{ name: r.name, isDir: true }],
    x: ev.clientX,
    y: ev.clientY,
    treePath: r.path,
  }
  armPress()
}

function onDragMouseMove(ev: MouseEvent) {
  const p = pressMove
  if (!p) return
  if (!dragState.value) {
    if (Math.abs(ev.clientX - p.x) < DRAG_THRESHOLD && Math.abs(ev.clientY - p.y) < DRAG_THRESHOLD) return
    beginDrag(p, ev)
  }
  if (dragGhost.value) {
    dragGhost.value.x = ev.clientX
    dragGhost.value.y = ev.clientY
  }
  // 落点按光标下的元素找：行/格子/树行都带 data-drop-dir，文件行没有
  const el = document.elementFromPoint(ev.clientX, ev.clientY) as HTMLElement | null
  const zone = el?.closest?.('[data-drop-dir]') as HTMLElement | null
  const dirPath = zone?.dataset.dropDir ?? ''
  const side = (zone?.dataset.dropSide ?? '') as Side | ''
  dropPath.value = dirPath && side && canDropInto(side, dirPath) ? dirPath : ''
  ev.preventDefault()
}

function onDragMouseUp() {
  const dragging = dragState.value
  const dst = dropPath.value
  if (dragging) lastDragEnd = performance.now()
  endPress()
  if (!dragging || !dst) return
  void moveToDir(dragging.side, dragging.base, dragging.items, dst)
}

/** 拖动中按 Esc 取消（不落任何改动） */
function onDragKey(ev: KeyboardEvent) {
  if (ev.key !== 'Escape' || !dragState.value) return
  lastDragEnd = performance.now()
  endPress()
}

/** 窗口失去焦点（切到别的应用）：鼠标松开可能收不到，直接收摊，避免状态卡住 */
function onDragBlur() {
  if (dragState.value) lastDragEnd = performance.now()
  endPress()
}

function isDraggingEntry(side: Side, name: string) {
  const d = dragState.value
  return !!d && d.side === side && d.items.some(i => i.name === name)
}
function isDropTarget(path: string) {
  return !!dropPath.value && normPath(dropPath.value) === normPath(path)
}

/** 能否落到该目录：同侧、非原地、且不是把目录拖进它自己或它的子目录 */
function canDropInto(side: Side, dirPath: string) {
  const d = dragState.value
  if (!d || d.side !== side) return false
  if (normPath(d.base) === normPath(dirPath)) return false
  return !d.items.some(i => i.isDir && pathWithin(dirPath, joinPath(d.base, i.name)))
}

/** 目标目录的现有名字：rename 在目标已存在时会静默覆盖，所以先列一遍再决定名字 */
async function listNamesAt(side: Side, path: string): Promise<Set<string>> {
  if (side === 'local') {
    const res = await invoke<DirListing>('list_local_dir', { path })
    return new Set(res.entries.map(e => e.name))
  }
  const backendId = activeSession.value?.backendId
  if (!backendId) throw new Error('未连接')
  const res = await invoke<DirListing>('sftp_list_dir', { sessionId: backendId, path })
  return new Set(res.entries.map(e => e.name))
}

/** 重名时取下一个可用名（a.txt → a (1).txt）：与粘贴同一口径，不覆盖任何已有项 */
function freeNameIn(taken: Set<string>, name: string) {
  const dot = name.lastIndexOf('.')
  const stem = dot > 0 ? name.slice(0, dot) : name
  const ext = dot > 0 ? name.slice(dot) : ''
  let n = 1
  for (;;) {
    const candidate = `${stem} (${n})${ext}`
    if (!taken.has(candidate)) return candidate
    n++
  }
}

/** 移动后树里源目录与目标目录的子项都可能变了：清缓存，展开着的重新列一遍 */
function dropTreeCache(paths: string[]) {
  for (const p of paths) {
    if (treeChildren.value[p] === undefined) continue
    delete treeChildren.value[p]
    if (treeExpanded.value[p]) void loadTreeChildren(p)
  }
}

/**
 * 把一批条目搬到另一个目录：先列目标目录 → 弹窗确认（重名会改名，写清结果）→ 逐项 rename。
 * 全程同侧，不产生传输；失败项留在原处并保持在选中态。
 */
async function moveToDir(side: Side, base: string, items: DragItem[], dstDir: string) {
  if (movingBusy.value) {
    toast('上一次移动还没结束', 'info', 1600)
    return
  }
  // 目标在自己或自己的子目录里：连带自己一起搬，动手前就排除
  const list = items.filter(i => !(i.isDir && pathWithin(dstDir, joinPath(base, i.name))))
  if (!list.length) return

  let taken: Set<string>
  try {
    taken = await listNamesAt(side, dstDir)
  } catch (e) {
    toast(`读取目标目录失败：${errText(e)}`, 'warn', 3200)
    return
  }

  /* 先算出最终名字再问：确认框里写的就是真正要落的名字 */
  const plan = list.map(it => {
    const to = taken.has(it.name) ? freeNameIn(taken, it.name) : it.name
    taken.add(to)
    return { name: it.name, isDir: it.isDir, to }
  })
  const renamed = plan.filter(p => p.to !== p.name)
  const dirs = plan.filter(p => p.isDir).length
  const where = side === 'local' ? '本机' : '远端'
  const ok = await confirmDialog(
    `将把${where} ${plan.length} 项移动到「${dstDir}」：\n${namePreview(plan)}`
      + (dirs ? `\n其中 ${dirs} 个文件夹会连同内部内容一并移动。` : '')
      + (renamed.length
        ? `\n目标已有同名项，将自动改名：${namePreview(renamed.map(p => ({ name: `${p.name} → ${p.to}` })), 2)}`
        : ''),
    '移动',
    { confirmText: '移动' },
  )
  if (!ok) return

  movingBusy.value = true
  const done: string[] = []
  const failed: string[] = []
  try {
    for (const p of plan) {
      const src = joinPath(base, p.name)
      const dst = joinPath(dstDir, p.to)
      try {
        await invokeSide(side, 'rename', { oldPath: src, newPath: dst })
        done.push(p.name)
      } catch (e) {
        failed.push(`${p.name}：${errText(e)}`)
        reportLog('error', SFTP_MANAGE_RENAME, `移动失败：${p.name}`, { src, dst, err: String(e) })
      }
    }
  } finally {
    movingBusy.value = false
    if (done.length) {
      reportLog('info', SFTP_MANAGE_RENAME, `移动 ${done.length} 项`, {
        from: base, to: dstDir, count: done.length, renamed: renamed.length,
      })
    }
    // 选区只摘掉真搬走的；失败的仍留在原处与选中态
    const sel = new Set(sideSel(side).value)
    for (const n of done) sel.delete(n)
    sideSel(side).value = sel
    void refreshSide(side)
    if (side === 'remote') dropTreeCache([base, dstDir])
    if (failed.length) toast(`移动 ${done.length} 项，${failed.length} 项失败：${failed[0]}`, 'warn', 3600)
    else if (done.length) {
      toast(`已移动 ${done.length} 项到「${dstDir}」${renamed.length ? `，${renamed.length} 项重名已改名` : ''}`, 'ok', 2400)
    }
  }
}

/** 复制选中项完整路径到系统剪贴板（多项换行分隔） */
async function copyPaths(side: Side, targets: FsEntry[]) {
  if (!targets.length) return
  const text = targets.map(t => joinPath(sidePath(side), t.name)).join('\n')
  await writeClipboardText(text)
  toast('路径已复制', 'ok')
}

/** 写系统剪贴板：优先 Clipboard API，失败降级 textarea + execCommand */
async function writeClipboardText(text: string) {
  try {
    await navigator.clipboard.writeText(text)
  } catch {
    const ta = document.createElement('textarea')
    ta.value = text
    ta.style.position = 'fixed'
    ta.style.opacity = '0'
    document.body.appendChild(ta)
    ta.select()
    document.execCommand('copy')
    document.body.removeChild(ta)
  }
}

/** 在终端打开：远程 → 应用内终端 cd 该目录；本地 → 系统终端打开该目录。
 *  传文件时定位到其所在目录。 */
function openInTerminal(side: Side, target?: FsEntry) {
  const p = target && target.type === 'dir'
    ? joinPath(sidePath(side), target.name)
    : sidePath(side)
  if (side === 'remote') {
    syncShellCwd(p)
    toast('已在终端打开', 'info', 1500)
  } else {
    invoke('local_open_terminal', { path: p })
      .then(() => toast('已在终端打开', 'info', 1500))
      .catch(e => toast(`打开终端失败：${e}`, 'warn'))
  }
}

/** 全选当前侧可见条目 */
function selectAll(side: Side) {
  sideSel(side).value = new Set(visibleEntries(sideRaw(side).value).map(e => e.name))
}

/* ---- 右键事件：源头一次性写全坐标/侧/目标 ---- */
function onRowContext(e: MouseEvent, side: Side, entry: FsEntry) {
  // 阻止 WKWebView 原生菜单，否则与自绘菜单同时弹出
  e.preventDefault()
  lastSide.value = side
  const sel = sideSel(side)
  // 右键未选中项 → 仅选该项；右键已选中项 → 保持多选
  if (!sel.value.has(entry.name)) sel.value = new Set([entry.name])
  menu.value = { x: e.clientX, y: e.clientY, side, targets: selectedEntries(side) }
}
function onBlankContext(e: MouseEvent, side: Side) {
  e.preventDefault()
  lastSide.value = side
  sideSel(side).value = new Set()
  menu.value = { x: e.clientX, y: e.clientY, side, targets: [] }
}

/* v-model 代理：ContextMenu 关闭即清空菜单状态 */
const menuVisible = computed({
  get: () => menu.value !== null,
  set: v => { if (!v) menu.value = null },
})
const menuX = computed(() => menu.value?.x ?? 0)
const menuY = computed(() => menu.value?.y ?? 0)
const menuItems = computed<MenuItem[]>(() => {
  const m = menu.value
  return m ? buildMenu(m.side, m.targets) : []
})

/* 图标 path d（24x24） */
const ICON = {
  mkdir: 'M4 7a2 2 0 012-2h3l2 2h7a2 2 0 012 2v8a2 2 0 01-2 2H6a2 2 0 01-2-2V7z M12 11v5M9.5 13.5h5',
  mkfile: 'M14 3H6a2 2 0 00-2 2v14a2 2 0 002 2h12a2 2 0 002-2V9z M14 3v6h6 M12 13v4M10 15h4',
  paste: 'M9 4h6a2 2 0 012 2h2a1 1 0 011 1v13a1 1 0 01-1 1H6a1 1 0 01-1-1V7a1 1 0 011-1h2a2 2 0 012-2z M9 4a2 2 0 012-2h2a2 2 0 012 2 M12 11v5M9.5 13.5h5',
  copy: 'M9 9h10v10H9z M5 15H4V4h11v1',
  cut: 'M8.5 7.5 19 18 M8.5 16.5 19 6 M6 6a2 2 0 100 4 2 2 0 000-4z M6 14a2 2 0 100 4 2 2 0 000-4z',
  rename: 'M4 20h4L19 9l-4-4L4 16v4z M14 6l4 4',
  perm: 'M7 11V8a5 5 0 0110 0v3 M5 11h14v10H5z M12 15v2',
  edit: 'M14 3H6a2 2 0 00-2 2v14a2 2 0 002 2h12a2 2 0 002-2V9z M14 3v6h6 M10 12l-2 2 2 2 M14 12l2 2-2 2',
  del: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13M10 11v5M14 11v5',
  path: 'M7 8h11M7 12h11M7 16h7 M4 7h.01M4 11h.01M4 15h.01',
  term: 'M4 5h16v14H4z M8 9l3 3-3 3 M13 15h3',
  all: 'M4 4h16v16H4z M9 9h6v6H9z',
  enter: 'M9 6l6 6-6 6 M5 12h10',
  file: 'M14 3H6a2 2 0 00-2 2v14a2 2 0 002 2h12a2 2 0 002-2V9z M14 3v6h6',
  up: 'M12 19V5M5 12l7-7 7 7',
  down: 'M12 5v14M5 12l7 7 7-7',
  downTo: 'M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z M12 10v5M9.5 13l2.5 2.5L14.5 13',
  refresh: 'M21 12a9 9 0 11-3-6.7L21 8 M21 3v5h-5',
}

/** 按场景构造菜单模型（空白/单项/多选） */
function buildMenu(side: Side, targets: FsEntry[]): MenuItem[] {
  if (!targets.length) {
    return [
      { label: '新建文件夹', icon: ICON.mkdir, action: () => startEdit(side, 'mkdir') },
      { label: '新建文件', icon: ICON.mkfile, action: () => startEdit(side, 'mkfile') },
      { divider: true },
      { label: '粘贴', icon: ICON.paste, shortcut: fmtCombo('⌘V'), disabled: !clipboard.value, action: () => void pasteTargets(side) },
      { divider: true },
      { label: '全选', icon: ICON.all, shortcut: fmtCombo('⌘A'), action: () => selectAll(side) },
      { label: '刷新', icon: ICON.refresh, action: () => void refreshSide(side) },
    ]
  }

  const single = targets.length === 1 ? targets[0]! : null
  const onlyFiles = targets.every(t => t.type !== 'dir')
  /** 选中项里有目录：传输走整棵递归（目录 → 目录），与上传/拖拽对称 */
  const hasDirs = !onlyFiles
  const items: MenuItem[] = []

  if (single) {
    items.push(single.type === 'dir'
      ? { label: '进入目录', icon: ICON.enter, action: () => onRowDblClick(side, single) }
      : { label: '编辑', icon: ICON.edit, shortcut: fmtCombo('⌘↵'), action: () => openEntriesInEditor(side, [single]) })
    items.push({ divider: true })
  }

  // 传输：文件直接入队，目录递归传整棵（onUpload/onDownload 内部已分流）
  {
    const isLocal = side === 'local'
    items.push({
      label: isLocal
        ? (hasDirs ? '上传到远程（递归）' : '上传到远程')
        : (hasDirs ? '下载到本地（递归）' : '下载到本地'),
      icon: isLocal ? ICON.up : ICON.down,
      disabled: !connected.value,
      action: () => {
        sideSel(side).value = new Set(targets.map(t => t.name))
        if (isLocal) onUpload()
        else onDownload()
      },
    })
    // 远端条目：另给一个「下载到…」——弹系统目录面板选一次性落点（不改默认下载目录）
    if (!isLocal) {
      items.push({
        label: hasDirs ? '下载到…（递归）' : '下载到…',
        icon: ICON.downTo,
        disabled: !connected.value,
        action: () => void downloadToPickedDir(targets),
      })
    }
    items.push({ divider: true })
  }

  if (onlyFiles && targets.length > 1) {
    items.push({
      label: `用编辑器打开 ${targets.length} 个文件`,
      icon: ICON.edit, shortcut: fmtCombo('⌘↵'),
      disabled: side === 'remote' && !connected.value,
      action: () => openEntriesInEditor(side, targets),
    })
    items.push({ divider: true })
  }

  items.push({ label: '复制', icon: ICON.copy, shortcut: fmtCombo('⌘C'), action: () => copySelection(side, 'copy') })
  items.push({ label: '剪切', icon: ICON.cut, shortcut: fmtCombo('⌘X'), action: () => copySelection(side, 'cut') })
  if (single) {
    items.push({ label: '重命名', icon: ICON.rename, shortcut: 'F2', action: () => startEdit(side, 'rename', single) })
    /* 权限对话框只挂远端：本机侧未接 chmod 命令 */
    if (side === 'remote') {
      items.push({
        label: '修改权限', icon: ICON.perm,
        disabled: !connected.value,
        action: () => openPermDialog(single),
      })
    }
  }
  items.push({
    label: targets.length > 1 ? `删除 ${targets.length} 项` : '删除',
    icon: ICON.del, shortcut: 'Del', danger: true,
    action: () => void deleteTargets(side, targets),
  })
  items.push({ divider: true })
  items.push({ label: '复制路径', icon: ICON.path, action: () => void copyPaths(side, targets) })
  /* 本地/远程菜单一致：单项时可在终端打开（文件 → 所在目录） */
  if (single) {
    items.push({
      label: single.type === 'dir' ? '在终端打开' : '在终端打开所在目录',
      icon: ICON.term,
      action: () => openInTerminal(side, single),
    })
  }
  return items
}

/* 行交互：单击选择（Ctrl/⌘ 多选）、双击目录进入、双击文件用编辑器打开 */
function onRowClick(side: Side, entry: FsEntry, e: MouseEvent) {
  // 拖动结束后浏览器会补一次 click（落点不在行上时也可能补到源行），别让它改选区
  if (performance.now() - lastDragEnd < 350) return
  lastSide.value = side
  const sel = side === 'local' ? localSelected : remoteSelected
  if (e.ctrlKey || e.metaKey) {
    const next = new Set(sel.value)
    next.has(entry.name) ? next.delete(entry.name) : next.add(entry.name)
    sel.value = next
  } else {
    sel.value = new Set([entry.name])
  }
}
/** SFTP → Shell：让远端交互式终端 `cd` 到指定目录，保持两侧 CWD 一致。
 *  终端里有未回车的半截命令时后端会跳过注入（避免半截命令被一起执行），
 *  此时提示用户：按 Enter 或 Ctrl-C 后自动恢复同步。 */
function syncShellCwd(path: string) {
  const backendId = activeSession.value?.backendId
  if (!backendId) return
  void invoke('sftp_sync_cwd', { sessionId: backendId, path }).catch((e) => {
    const msg = String(e)
    if (msg.startsWith('SHELL_BUSY')) {
      toast('终端有未回车的输入，已跳过目录同步（按 Enter 或 Ctrl-C 后恢复）', 'warn', 2600)
      return
    }
    console.warn('sftp_sync_cwd 失败:', e)
  })
}

function onRowDblClick(side: Side, entry: FsEntry) {
  lastSide.value = side
  const sel = side === 'local' ? localSelected : remoteSelected
  if (entry.type === 'dir') {
    sel.value = new Set()
    if (side === 'local') {
      navigateLocal(joinPath(localPath.value, entry.name))
    } else {
      const next = joinPath(remotePath.value, entry.name)
      void loadRemote(next)
      syncShellCwd(next)
    }
  } else {
    sel.value = new Set([entry.name])
    openEntriesInEditor(side, [entry])
  }
}

function goUp(side: 'local' | 'remote') {
  if (side === 'local') navigateLocal(parentPath(localPath.value))
  else {
    const next = parentPath(remotePath.value)
    void loadRemote(next)
    syncShellCwd(next)
  }
}
function gotoCrumb(side: 'local' | 'remote', path: string) {
  if (side === 'local') navigateLocal(path)
  else {
    void loadRemote(path)
    syncShellCwd(path)
  }
}
function changeSort(side: 'local' | 'remote', key: SortKey) {
  const s = side === 'local' ? localSort : remoteSort
  if (s.value.key === key) s.value.dir = (s.value.dir * -1) as 1 | -1
  else s.value = { key, dir: 1 }
}

/* ---- 表头列宽拖拽：全列弹性（flex-grow 比例），分隔线精确跟随鼠标 ----
 * 列宽模型（box-sizing:border-box + flex-basis:0，实测校准）：
 *   列 border-box 宽 = 本列(内边距+边框) + (条宽 − Σ各列(内边距+边框)) × grow / Σgrow
 * 即 grow 分的只是「内容宽」这一份，每列的内边距/边框是加在上面的定值。
 * 所以指针给出的目标 border-box 宽必须先扣掉本列的这部分换算成内容宽，
 * 再按比例写 grow，否则分隔线会恒定差出 7px 以上。
 * 拖动只在分隔线两侧的两列之间转移 grow（两列内容宽之和不变），
 * 因此其余列、整条总宽都不受影响，表头永远铺满栏宽、不会溢出。 */
type ColKey = 'name' | 'size' | 'kind' | 'time' | 'perm' | 'user' | 'group'
/* 列的最小 border-box 宽，须与 style.css 里各 .lh- 与 .row- 列的 min-width 一致 */
const COL_MIN: Record<ColKey, number> = {
  name: 100, size: 50, kind: 54, time: 118, perm: 76, user: 60, group: 60,
}
/* grow 基准 = 各列在 1100px 条宽下的内容宽（合计 982 = 1100 − Σ内边距/边框），
 * 于是默认渲染恰好复刻旧的固定列宽：名称 626 / 大小 64 / 类型 56 / 修改时间 118 /
 * 权限 84 / 用户 76 / 用户组 76；栏宽变化时各列按比例伸缩。 */
const colG = ref<Record<ColKey, number>>({
  name: 609, size: 47, kind: 39, time: 101, perm: 67, user: 59, group: 60,
})
let colDrag: {
  a: ColKey
  b: ColKey
  sum: number
  aLeft: number
  padA: number
  pairContent: number
  minA: number
  minB: number
  raf: number
  targetG: number
} | null = null

/* 一列 grow 分配之外的固定开销：左右内边距 + 左右边框 */
function colBoxPad(el: HTMLElement) {
  const cs = getComputedStyle(el)
  return parseFloat(cs.paddingLeft) + parseFloat(cs.paddingRight)
    + parseFloat(cs.borderLeftWidth) + parseFloat(cs.borderRightWidth)
}

function colPaneStyle() {
  return {
    '--cg-name': colG.value.name,
    '--cg-size': colG.value.size,
    '--cg-kind': colG.value.kind,
    '--cg-time': colG.value.time,
    '--cg-perm': colG.value.perm,
    '--cg-user': colG.value.user,
    '--cg-group': colG.value.group,
  }
}

function startColResize(e: MouseEvent, a: ColKey, b: ColKey) {
  if (e.button !== 0) return
  // mousedown 阻止排序切换；mouseup 按把手 click.stop 吞掉 click，排序免疫
  e.preventDefault()
  e.stopPropagation()
  // 把手挂在左列右缘：父元素 = A 列，下一个兄弟 = B 列
  const aEl = (e.currentTarget as HTMLElement).parentElement
  const bEl = aEl ? (aEl.nextElementSibling as HTMLElement | null) : null
  if (!aEl || !bEl) return
  const padA = colBoxPad(aEl)
  const padB = colBoxPad(bEl)
  const pairContent = aEl.offsetWidth + bEl.offsetWidth - padA - padB
  if (pairContent <= 0) return
  // 拖拽期间 A 左缘与两列内容宽之和都不变，一次量好后每次移动零重排
  colDrag = {
    a, b,
    sum: colG.value[a] + colG.value[b],
    aLeft: aEl.getBoundingClientRect().left,
    padA,
    pairContent,
    minA: Math.max(0, COL_MIN[a] - padA),
    minB: Math.max(0, COL_MIN[b] - padB),
    raf: 0,
    targetG: colG.value[a],
  }
  document.body.style.cursor = 'col-resize'
  document.body.style.userSelect = 'none'
  window.addEventListener('mousemove', onColMove)
  window.addEventListener('mouseup', onColEnd)
}

function onColMove(e: MouseEvent) {
  if (!colDrag) return
  const { padA, pairContent, minA, minB } = colDrag
  // 指针 → A 的 border-box 目标宽 → 内容宽；钳制在 [A.min, 配对内容宽 − B.min]
  const wantContent = e.clientX - colDrag.aLeft - padA
  const clamped = Math.min(pairContent - minB, Math.max(minA, wantContent))
  colDrag.targetG = colDrag.sum * (clamped / pairContent)
  if (colDrag.raf) return
  colDrag.raf = requestAnimationFrame(applyColGrow)
}

/* 把本次拖动算出的 grow 落到两列上（配对总和不变） */
function applyColGrow() {
  if (!colDrag) return
  colDrag.raf = 0
  colG.value[colDrag.a] = colDrag.targetG
  colG.value[colDrag.b] = colDrag.sum - colDrag.targetG
}

function onColEnd() {
  window.removeEventListener('mousemove', onColMove)
  window.removeEventListener('mouseup', onColEnd)
  if (colDrag?.raf) cancelAnimationFrame(colDrag.raf)
  // 松手可能发生在最后一次 mousemove 与下一帧之间，这里补落一次，避免差几像素
  applyColGrow()
  document.body.style.cursor = ''
  document.body.style.userSelect = ''
  colDrag = null
}

/* 顶栏刷新：本地与远端（若已连接）同时重载当前目录 */
function refreshAll() {
  void loadLocal(localPath.value)
  void loadRemote(remotePath.value)
}

/* 远端目录跟随活动后端会话：建立连接 → 加载登录默认目录；
   断开（backendId 置空）或切换会话 → 清空残留，避免把上一台主机的文件展示给新会话 */
watch(() => activeSession.value?.backendId, (id) => {
  remoteRaw.value = []
  remotePath.value = '/'
  remoteSelected.value = new Set()
  remoteLoading.value = false
  remoteReqSeq++ // 使在飞的旧会话请求全部过期
  resetTree()
  // 远程桌面（VNC / RDP）会话没有 SFTP 通道：跳过列目录与空闲超时下发，
  // 否则后端会回「会话不存在或已关闭」
  const desktopSession = !!id && !!activeSession.value && isDesktopSession(activeSession.value)
  if (!desktopSession) {
    applySftpIdleTimeout(id)
    // ssh:// 外部连接不自动列目录：那会另开一条 SFTP 通道（后端也会拒绝）
    if (id && !extTerminal.value) void loadRemote()
  }
})

/* 远端目录一变：路径条回写、树上把这条路径摊开（历史在 loadRemote 成功处记） */
watch(remotePath, (p) => {
  pathDraft.value = p
  void revealInTree(p)
}, { immediate: true })

/** SFTP 通道空闲自动关闭阈值下发（秒，0 = 常驻不关）：
 *  行为设置单一事实源在前端，Rust 侧不读 app_config.json（见 ssh/sftp.rs SftpState） */
function applySftpIdleTimeout(id: string | undefined) {
  if (!id || !isTauri) return
  // 远程桌面会话没有 SFTP 通道，别去下发空闲超时
  if (activeSession.value && isDesktopSession(activeSession.value)) return
  const sec = Math.max(0, Math.trunc(savedSettings.sftpIdleTimeoutSec) || 0)
  void invoke('sftp_set_idle_timeout', { sessionId: id, sec })
    .catch(e => reportLog('debug', SFTP_MANAGE_REMOVE, '设置 SFTP 空闲超时失败', { err: String(e) }))
}

// 改设置即刻对已建立的会话生效，无需重连
watch(() => savedSettings.sftpIdleTimeoutSec, () => applySftpIdleTimeout(activeSession.value?.backendId))

/* Shell → SFTP：终端执行 cd 后后端经 0x08 帧上报新 CWD，文件树同步跳转。
   仅当上报路径与当前远端目录不同时才刷新，避免 SFTP 导航触发的回环。 */
watch(activeSftpCwd, (cwd) => {
  if (!cwd || cwd === remotePath.value) return
  remotePath.value = cwd
  remoteSelected.value = new Set()
  void loadRemote(cwd)
})

/* ---- Dock tab 切换（状态在 store，供顶部工具栏等外部入口同步） ---- */
const activeTab = dockTab

/* 外部连接（堡垒机 ssh:// / sftp:// 链接）的通道门禁：
 * 一条连接只允许一条通道 —— terminal 会话的唯一通道是 PTY，SFTP 与端口转发
 * 都要另开通道，因而隐藏入口；sftp 会话反过来没有终端，SFTP 就是它的主视图 */
const extTerminal = computed(() => activeSession.value?.host.external === 'terminal')
/** 远程桌面（VNC / RDP）会话没有 SFTP 通道：文件管理页签不出现 */
const activeDesktop = computed(() => !!activeSession.value && isDesktopSession(activeSession.value))
const externalActive = computed(() => !!activeSession.value?.host.external)
watch([extTerminal, externalActive], ([terminal, external]) => {
  if (!external) return
  if (dockTab.value === 'sftp' && terminal) dockTab.value = 'log'
  if (dockTab.value === 'tunnel') dockTab.value = 'log'
}, { immediate: true })

function switchTab(tab: 'sftp' | 'log' | 'tunnel' | 'jump') {
  activeTab.value = tab
  expandDock() // 折叠状态下点击 tab 时一并展开
}

/* ---- 应用日志（数据源：stores/applog，后端 Hub 订阅推送；面板显示 = 磁盘文件内容） ----
   日志行模型 PanelLogEntry 由 store 提供（id=seq 全局唯一、time 已格式化、msg 含 kv 文本）。
   SFTP 队列事件经 report() 上报后端统一打 seq/ts，再由订阅回推显示，不经本地直插。 */

const LEVEL_FILTERS: Array<{ key: LogLevel | 'ALL'; label: string }> = [
  { key: 'ALL', label: '全部' },
  { key: 'INFO', label: 'INFO' },
  { key: 'WARN', label: 'WARN' },
  { key: 'ERROR', label: 'ERROR' },
  { key: 'DEBUG', label: 'DEBUG' },
]
const levelFilter = ref<LogLevel | 'ALL'>('ALL')
const filteredLogs = computed(() =>
  // 始终返回新数组：ALL 时也 slice()，否则原地 push 不改变引用，watch 不会触发
  levelFilter.value === 'ALL'
    ? logs.value.slice()
    : logs.value.filter(l => l.level === levelFilter.value),
)
const levelCounts = computed(() => {
  const c: Record<LogLevel, number> = { INFO: 0, WARN: 0, ERROR: 0, DEBUG: 0 }
  for (const l of logs.value) c[l.level]++
  return c
})

const autoScroll = ref(true)
// 日志自动换行（纯视图偏好，默认开启，随 ui_state 节持久化）；关闭时长行单行横向滚动。
// 本组件晚于启动快照挂载，初始值直接读快照；onConfigLoad 处理导入重载后的再 hydrate。
const logWrap = ref(getSnapshot()?.uiState.logWrap !== false)
let wrapHydrated = true
onConfigLoad(snap => {
  wrapHydrated = false
  logWrap.value = snap.uiState.logWrap !== false
  wrapHydrated = true
})
watch(
  logWrap,
  v => {
    if (!wrapHydrated) return
    patchUiState({ logWrap: v })
  },
  { flush: 'sync' },
)
const logListEl = ref<HTMLElement | null>(null)

const STICK_GAP = 24 // 距底部小于该值视为"贴底"
function isAtBottom() {
  const el = logListEl.value
  return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < STICK_GAP
}
function scrollLogToBottom() {
  const el = logListEl.value
  if (el) el.scrollTop = el.scrollHeight
}
// 手动上滚查看历史 → 自动暂停跟随；滚回底部 → 自动恢复跟随
function onLogScroll() {
  autoScroll.value = isAtBottom()
}
// 点击按钮：跟随中 → 暂停跟随；暂停中 → 立即回到底部并恢复跟随
function toggleAutoScroll() {
  if (autoScroll.value) {
    autoScroll.value = false
  } else {
    autoScroll.value = true
    scrollLogToBottom()
  }
}
watch(filteredLogs, async () => {
  // 搜索状态下由匹配跳转控制滚动位置，不强制贴底
  if (activeTab.value === 'log' && autoScroll.value && !searchActive.value) {
    await nextTick()
    scrollLogToBottom()
  }
})
watch(activeTab, async (tab) => {
  if (tab === 'log') {
    await nextTick()
    // 切回日志 tab 时按当前跟随状态决定位置
    if (autoScroll.value) scrollLogToBottom()
  }
})
function clearLogs() {
  // 清空后端内存缓冲 + 前端显示（磁盘文件不受影响）
  void clearAppLogs()
}

/* ---- 日志搜索（关键字高亮 + 上/下匹配跳转，可与级别筛选叠加） ---- */
const searchVisible = ref(false)
const keyword = ref('')
const caseSensitive = ref(false)
const currentMatchIdx = ref(0)
const searchInputEl = ref<HTMLInputElement | null>(null)

const searchActive = computed(() => searchVisible.value && keyword.value.length > 0)

function matchText(msg: string) {
  const kw = keyword.value
  if (!kw) return false
  return caseSensitive.value ? msg.includes(kw) : msg.toLowerCase().includes(kw.toLowerCase())
}

// 当前级别筛选结果内的全部匹配行 id
const matchIds = computed(() =>
  searchActive.value ? filteredLogs.value.filter(l => matchText(l.msg)).map(l => l.id) : [],
)
const currentMatchId = computed(() => matchIds.value[currentMatchIdx.value] ?? null)

async function openSearch() {
  searchVisible.value = true
  await nextTick()
  searchInputEl.value?.focus()
  searchInputEl.value?.select()
}
function closeSearch() {
  searchVisible.value = false
}
// Ctrl/⌘+F 全局唤起搜索（自动切到日志 tab 并展开面板）
function revealSearch() {
  activeTab.value = 'log'
  expandDock()
  openSearch()
}
function onFindShortcut(e: KeyboardEvent) {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'f') {
    e.preventDefault()
    revealSearch()
  }
}
// 标题栏搜索按钮通过 searchTick 触发
watch(searchTick, revealSearch)
function gotoMatch(dir: 1 | -1) {
  const n = matchIds.value.length
  if (!n) return
  currentMatchIdx.value = (currentMatchIdx.value + dir + n) % n
}

// 关键字 / 大小写变化：回到第一个匹配；匹配数减少时收敛索引
watch([keyword, caseSensitive], () => { currentMatchIdx.value = 0 })
watch(matchIds, (ids) => {
  if (currentMatchIdx.value > ids.length - 1) {
    currentMatchIdx.value = Math.max(0, ids.length - 1)
  }
})
// 当前匹配行滚入可视区域
watch([currentMatchId, searchVisible], async () => {
  if (!searchActive.value) return
  await nextTick()
  logListEl.value
    ?.querySelector('.log-row.match-current')
    ?.scrollIntoView({ block: 'nearest' })
})

// 将消息文本按匹配位置拆分为片段（不用 v-html，避免日志内容 XSS）
function highlightParts(msg: string): Array<{ text: string; hit: boolean }> {
  const kw = keyword.value
  if (!searchActive.value || !kw) return [{ text: msg, hit: false }]
  const hay = caseSensitive.value ? msg : msg.toLowerCase()
  const needle = caseSensitive.value ? kw : kw.toLowerCase()
  const parts: Array<{ text: string; hit: boolean }> = []
  let i = 0
  let p = hay.indexOf(needle)
  while (p !== -1) {
    if (p > i) parts.push({ text: msg.slice(i, p), hit: false })
    parts.push({ text: msg.slice(p, p + kw.length), hit: true })
    i = p + kw.length
    p = hay.indexOf(needle, i)
  }
  if (i < msg.length) parts.push({ text: msg.slice(i), hit: false })
  return parts
}

/* resizer 拖拽 */
const dockEl = ref<HTMLElement | null>(null)
const isResizing = ref(false)
let dragging = false
let pendingY = 0
let rafId = 0

/* ---- SFTP 双栏分割拖拽（本地/远程宽度占比，持久化在 store.sftpLocalRatio） ---- */
const isSplitting = ref(false)
let splitting = false
let splitStartX = 0
let splitStartRatio = 0.5
let splitUsableW = 0   // sftp-main 宽度 - 中间传输列宽度
let pendingX = 0
let splitRaf = 0

function startSplitDrag(e: MouseEvent) {
  e.preventDefault()
  const mainEl = (e.target as HTMLElement).closest('.sftp-main') as HTMLElement | null
  if (!mainEl) return
  splitting = true
  isSplitting.value = true
  splitStartX = e.clientX
  pendingX = e.clientX // 初始化，防止单击时 onUp 收尾用残留值计算 dx
  splitStartRatio = sftpLocalRatio.value
  // 占比只作用于「本机栏 + 远程栏」，目录树那段宽度不参与均分
  splitUsableW = mainEl.getBoundingClientRect().width - sftpTreeWidth.value
  document.body.style.userSelect = 'none'
  document.body.style.cursor = 'col-resize'
}

/** 双击恢复均分 */
function onSplitDblClick(e: MouseEvent) {
  e.preventDefault()
  sftpLocalRatio.value = 0.5
}

function applySplit() {
  splitRaf = 0
  if (!splitUsableW) return
  const dx = pendingX - splitStartX
  sftpLocalRatio.value = Math.min(0.8, Math.max(0.2, splitStartRatio + dx / splitUsableW))
}

function endSplitDrag() {
  splitting = false
  isSplitting.value = false
  if (splitRaf) { cancelAnimationFrame(splitRaf); splitRaf = 0 }
  if (!dragging) {
    document.body.style.userSelect = ''
    document.body.style.cursor = ''
  }
}

const HEAD_H = 40        // 标题栏高度（与 CSS .dock-head / .dock.collapsed 保持一致），拖拽下限
const MIN_H = 120        // 视为"可用"的最小高度，低于此展开时自动恢复
const COLLAPSE_GAP = 48  // 触底后继续下拉该距离 → 自动折叠，并记住可用高度
const EXPAND_GAP = 24    // 折叠态上拉超过该距离 → 展开；折叠/展开在同一次拖拽内可反复切换
// 可用高度统一存于全局 dockHeight（折叠态下保留，展开/重启无缝恢复）

/** 实时几何：以 workspace / tabs 的真实矩形为基准，避免硬编码
 *  标题栏/Tab/状态栏高度常量（边框、macOS 安全区造成 1~2px 偏差即出现顶缝） */
function geometry() {
  const el = dockEl.value
  const ws = el?.parentElement
  if (!el || !(ws instanceof HTMLElement)) return null
  const wsRect = ws.getBoundingClientRect()
  const tabsEl = ws.querySelector(':scope > .tabs')
  const tabsBottom = tabsEl?.getBoundingClientRect().bottom ?? wsRect.top
  return { wsBottom: wsRect.bottom, tabsBottom }
}

function startDrag(e: MouseEvent) {
  dragging = true
  isResizing.value = true
  pendingY = e.clientY
  if (!dockCollapsed.value) {
    // 从真实渲染高度同步（内联绑定值通常即此值，保险一次）
    const cur = dockEl.value?.offsetHeight ?? 0
    if (cur >= MIN_H) dockHeight.value = cur
  }
  document.body.style.userSelect = 'none'
  document.body.style.cursor = 'ns-resize'
}

function endDrag() {
  dragging = false
  isResizing.value = false
  if (rafId) {
    cancelAnimationFrame(rafId)
    rafId = 0
  }
  if (!splitting) {
    document.body.style.userSelect = ''
    document.body.style.cursor = ''
  }
}

function applyHeight() {
  rafId = 0
  const g = geometry()
  if (!g) return
  // 期望高度 = workspace 底边 - 鼠标Y；上限 = workspace 底边 - Tab 栏真实底边
  const h = g.wsBottom - pendingY
  const max = g.wsBottom - g.tabsBottom

  if (!dockCollapsed.value) {
    // 已到下限（保留标题栏）仍继续下拉超过阈值 → 自动折叠。
    // 注意：不结束拖拽手势，反向拉回超过展开阈值可在同一次拖拽内立即重新展开
    if (h <= HEAD_H - COLLAPSE_GAP) {
      dockCollapsed.value = true // dockHeight 保留，展开无缝恢复
      return
    }
    const clamped = Math.min(Math.max(h, HEAD_H), max)
    dockHeight.value = clamped
    return
  }

  // 折叠态：上拉超过阈值 → 展开，高度继续实时跟随鼠标
  if (h >= HEAD_H + EXPAND_GAP) {
    dockCollapsed.value = false
    dockHeight.value = Math.min(Math.max(h, HEAD_H), max)
  }
}

function onMove(e: MouseEvent) {
  if (splitting) {
    pendingX = e.clientX
    if (!splitRaf) splitRaf = requestAnimationFrame(applySplit)
  }
  if (treeSplitting) {
    treePendingX = e.clientX
    if (!treeRaf) treeRaf = requestAnimationFrame(applyTreeDrag)
  }
  if (!dragging) return
  pendingY = e.clientY
  if (!rafId) rafId = requestAnimationFrame(applyHeight)
}
function onUp() {
  if (splitting) {
    endSplitDrag()
    applySplit() // 收尾：应用最后一次 pendingX
  }
  if (treeSplitting) {
    endTreeDrag()
    applyTreeDrag()
  }
  if (!dragging) return
  endDrag()
  applyHeight() // 收尾：应用最后一次 pendingY
}

/* 展开 / 折叠 */
function expandDock() {
  if (!dockCollapsed.value) return
  if (dockHeight.value < MIN_H) dockHeight.value = DOCK_DEFAULT_HEIGHT
  dockCollapsed.value = false
}

function toggleDock() {
  if (dockCollapsed.value) expandDock()
  else dockCollapsed.value = true
}
/* ---- SFTP 快捷键：作用于最后交互的一侧；右键菜单打开/输入框聚焦时不介入 ---- */
function onSftpShortcut(e: KeyboardEvent) {
  if (!dockVisible.value || activeTab.value !== 'sftp') return
  if (menu.value) return // 菜单有自己的键盘行为（Esc/方向/Enter）
  // 确认弹窗开着时键盘全归它：否则 Enter 既是「确定删除」又会穿透到列表打开条目
  if (confirmState.visible.value) return
  const el = e.target as HTMLElement | null
  if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) return
  const side = lastSide.value
  const meta = e.metaKey || e.ctrlKey
  const key = e.key.toLowerCase()

  if (meta && key === 'c') {
    e.preventDefault()
    copySelection(side, 'copy')
  } else if (meta && key === 'x') {
    e.preventDefault()
    copySelection(side, 'cut')
  } else if (meta && key === 'v') {
    e.preventDefault()
    void pasteTargets(side)
  } else if (meta && key === 'a') {
    e.preventDefault()
    selectAll(side)
  } else if (e.key === 'F2') {
    const t = selectedEntries(side)
    if (t.length === 1) startEdit(side, 'rename', t[0])
  } else if (e.key === 'Delete' || e.key === 'Backspace') {
    const t = selectedEntries(side)
    if (t.length) void deleteTargets(side, t)
  } else if (meta && key === 'enter') {
    // ⌘↵ 对应右键菜单的「编辑」（本机/远端文件，支持多选批量）
    const t = selectedEntries(side)
    if (t.length) openEntriesInEditor(side, t)
  } else if (e.key === 'Enter') {
    const t = selectedEntries(side)
    if (t.length === 1) onRowDblClick(side, t[0]!)
  }
}

onMounted(() => {
  // 订阅后端应用日志流（replay + 增量；幂等，多订阅者广播）
  subscribeAppLogs()
  // 首次打开解析下载目录：设置留空 → 系统下载目录/rhost（不存在时自动创建）
  void syncDownloadDirToSetting()
  // 组件重挂时活动会话可能早已在线（watch 不会补发），主动加载一次远端默认目录
  if (activeSession.value?.backendId) resetTree()
  if (activeSession.value?.backendId && !extTerminal.value) void loadRemote()

  // 视口适配：上次保存的高度可能超出当前窗口（换显示器/全屏化），
  // 以 workspace / tabs 真实矩形夹取，上限即 Tab 下沿
  const g = geometry()
  if (g) {
    const maxH = g.wsBottom - g.tabsBottom
    if (maxH >= HEAD_H) dockHeight.value = Math.min(dockHeight.value, maxH)
    if (dockHeight.value < HEAD_H) dockHeight.value = DOCK_DEFAULT_HEIGHT
  }

  document.addEventListener('mousemove', onMove)
  document.addEventListener('mouseup', onUp)
  document.addEventListener('keydown', onFindShortcut)
  document.addEventListener('keydown', onSftpShortcut)
  // 编辑器在前台改文件时 rhost 在后台：回来立刻补一轮编辑轮询，不等被节流的定时器
  window.addEventListener('focus', onEditWake)
  document.addEventListener('visibilitychange', onEditWake)

  // 拖拽上传：路径由 webview 级拖放事件给出（多选文件/多选文件夹一次全给），
  // 只在落点位于文件栏主体内时建任务——落在 AI 聊天附件区则归那边处理，不劫持成上传。
  // 两条分支各记一条日志：「事件没到」和「落点没命中」在界面上是同一个没反应，
  // 只有把落点与区域矩形一起落盘才能分辨。
  dropStop = watchFileDrop(dropZone, (inside) => { dropHint.value = inside }, paths => {
    reportLog('info', SFTP_DROP_ACCEPTED, '拖入文件栏，按拖入项建上传任务', {
      name: baseNameOf(paths[0] ?? ''), count: paths.length, dir: 'up', to: remotePath.value,
    })
    void uploadLocalPaths(paths)
  }, (paths, pos) => {
    // 文件栏没显示（页签切走/未连接）时 zone 为空，本就谈不上命中，不记
    const el = dropZone()
    if (!el) return
    const r = el.getBoundingClientRect()
    const c = dropToCss(pos)
    reportLog('info', SFTP_DROP_MISSED, '拖入落点在文件栏主体之外，未建任务', {
      name: baseNameOf(paths[0] ?? ''), count: paths.length, dir: 'up',
      pos: `${Math.round(pos.x)},${Math.round(pos.y)}`,
      css: `${Math.round(c.x)},${Math.round(c.y)}`,
      zone: `${Math.round(r.left)},${Math.round(r.top)} → ${Math.round(r.right)},${Math.round(r.bottom)}`,
      os: detectPlatform(), dpr: window.devicePixelRatio || 1,
    })
  })
})
onUnmounted(() => {
  dropStop?.()
  dropStop = null
  endPress() // 拖动中卸载（切页/切会话）：把临时的 mousemove/mouseup 监听一起摘掉
  if (editTimer) { clearInterval(editTimer); editTimer = null }
  document.removeEventListener('mousemove', onMove)
  document.removeEventListener('mouseup', onUp)
  document.removeEventListener('keydown', onFindShortcut)
  document.removeEventListener('keydown', onSftpShortcut)
  window.removeEventListener('focus', onEditWake)
  document.removeEventListener('visibilitychange', onEditWake)
  // 浮层仍打开时卸载：watcher 不会触发，这里兜底摘掉 document 监听
  document.removeEventListener('mousedown', onQueueDismiss, true)
  document.removeEventListener('keydown', onQueueDismiss, true)
  document.removeEventListener('mousedown', onHistoryDismiss, true)
  document.removeEventListener('keydown', onHistoryDismiss, true)
})
</script>

<template>
  <section ref="dockEl" class="dock" :class="{ collapsed: dockCollapsed, resizing: isResizing }"
           :style="{ height: dockHeight + 'px' }">
    <div class="dock-resizer" title="拖拽调整高度（下拉到底折叠，折叠时上拉展开）· 双击折叠 / 展开"
         @mousedown.prevent="startDrag" @dblclick="toggleDock"></div>

    <div class="dock-head">

      <button class="dock-tab" :class="{ active: activeTab === 'log' }" title="日志"
              @click="switchTab('log')">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <polyline points="4 17 10 11 4 5"></polyline>
          <line x1="12" y1="19" x2="20" y2="19"></line>
        </svg>
        日志
      </button>

      <button v-if="!externalActive" class="dock-tab" :class="{ active: activeTab === 'tunnel' }" title="端口转发"
              @click="switchTab('tunnel')">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <circle cx="5" cy="12" r="2.5"></circle>
          <circle cx="19" cy="12" r="2.5"></circle>
          <path d="M7.5 12h9"></path>
        </svg>
        端口转发
      </button>

      <button v-if="!extTerminal && !activeDesktop" class="dock-tab" :class="{ active: activeTab === 'sftp' }" title="文件管理"
              @click="switchTab('sftp')">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path>
        </svg>
        文件
      </button>

      <button class="dock-tab" :class="{ active: activeTab === 'jump' }" title="跳板路由"
              @click="switchTab('jump')">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <path d="M4 7h6a4 4 0 0 1 4 4v2a4 4 0 0 0 4 4h2"></path>
          <circle cx="4" cy="7" r="2"></circle>
          <circle cx="20" cy="17" r="2"></circle>
        </svg>
        跳板
      </button>

      <div class="spacer"></div>

      <button class="dock-toggle" title="收起 / 展开" @click="toggleDock">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"
             stroke-linecap="round" stroke-linejoin="round">
          <polyline points="6 9 12 15 18 9"></polyline>
        </svg>
      </button>

      <button class="dock-toggle" title="关闭面板" @click="closeDock">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"
             stroke-linecap="round" stroke-linejoin="round">
          <line x1="18" y1="6" x2="6" y2="18"></line>
          <line x1="6" y1="6" x2="18" y2="18"></line>
        </svg>
      </button>
    </div>

    <div class="dock-body">
      <!-- 跳板路由（全局配置：目标主机经由哪台跳板机连接） -->
      <div class="dock-pane" :class="{ show: activeTab === 'jump' }">
        <JumpRoutesPanel />
      </div>

      <!-- SFTP -->
      <div class="dock-pane" :class="{ show: activeTab === 'sftp' }">
        <div class="sftp">
          <!-- 顶栏：左=当前远程目录（可输入跳转），中=工具组，右=下载落点与传输记录 -->
          <div class="sftp-topbar">
            <div class="sftp-path">
              <span class="led" :class="{ off: !connected }"></span>
              <input
                v-model="pathDraft"
                class="path-input"
                type="text"
                spellcheck="false"
                autocomplete="off"
                placeholder="/"
                :disabled="!connected || !isTauri"
                :title="connected ? '当前远程目录；输入绝对路径后回车跳转' : '未连接到远程主机'"
                @keydown.enter.prevent="commitPath"
                @keydown.esc.prevent="pathDraft = remotePath"
                @blur="pathDraft = remotePath"
              />
              <span class="path-host" :class="{ off: !connected }">{{ connected ? activeHost?.id : '未连接' }}</span>
            </div>

            <div class="sftp-tools">
              <div class="tool-menu">
                <button class="sftp-btn" :class="{ on: historyOpen }" title="本次连接内访问过的远程目录"
                        @click="historyOpen = !historyOpen">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M3 12a9 9 0 109-9"/><path d="M3 4v5h5"/><path d="M12 7v5l3 2"/>
                  </svg>
                  历史
                </button>
                <div v-if="historyOpen" class="tool-pop">
                  <div v-if="!remoteHistory.length" class="tool-pop-empty">暂无访问记录</div>
                  <button v-for="p in remoteHistory" :key="p" class="tool-pop-item"
                          :class="{ now: p === remotePath }" @click="pickHistory(p)">{{ p }}</button>
                </div>
              </div>
              <button class="sftp-btn" title="刷新本地与远端目录" @click="refreshAll">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M21 12a9 9 0 11-3-6.7L21 8"/><path d="M21 3v5h-5"/>
                </svg>
                刷新
              </button>
              <button class="sftp-btn" title="上一级目录" :disabled="!connected" @click="goUp('remote')">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M19 12H5M12 19l-7-7 7-7"/>
                </svg>
                上一级
              </button>
              <button class="sftp-btn"
                      :title="`选择本机文件上传到 ${remotePath}`"
                      :disabled="!connected" @click="onUploadOrPicker">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M12 19V5M5 12l7-7 7 7"/>
                </svg>
                上传
              </button>
              <button class="sftp-btn" :class="{ ready: remoteSel.length }"
                      :title="remoteSel.length ? `下载选中的 ${remoteSel.length} 项（目录按整棵递归下载）` : '先在文件列表中选择文件'"
                      :disabled="!remoteSel.length" @click="onDownload">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M12 5v14M5 12l7 7 7-7"/>
                </svg>
                下载
              </button>
              <button class="sftp-btn" title="在当前远程目录新建文件夹" :disabled="!connected"
                      @click="startEdit('remote', 'mkdir')">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2-2z"/>
                  <path d="M12 11v5M9.5 13.5h5" stroke-width="2.2"/>
                </svg>
                新建
              </button>
              <button class="sftp-btn" :title="sftpViewMode === 'list' ? '切换为网格视图' : '切换为列表视图'"
                      @click="sftpViewMode = sftpViewMode === 'list' ? 'grid' : 'list'">
                <svg v-if="sftpViewMode === 'list'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/>
                  <rect x="3" y="14" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/>
                </svg>
                <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M8 6h13M8 12h13M8 18h13"/><path d="M3 6h.01M3 12h.01M3 18h.01" stroke-width="3"/>
                </svg>
              </button>
            </div>

            <div class="sftp-side right">
              <!-- 本机栏隐藏时（默认）下载落点没有别的入口，这里直接给出并可更换 -->
              <button v-if="!showLocalPane" class="sftp-btn"
                      :title="`下载保存目录：${localPath}（点击更换本机目录）`"
                      @click="pickDownloadDir">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z"/>
                  <path d="M12 10v5M9.5 13l2.5 2.5L14.5 13"/>
                </svg>
                下载到 {{ shortLocal(localPath) }}
              </button>
              <!-- 传输记录：点击弹出右上角浮层（不占正文空间）；按钮常驻显示活动指示灯、
                   任务数与一行进度摘要，收起时也看得到进行中/失败/完成 -->
              <button class="sftp-btn queue-trigger" :class="{ on: queueOpen }"
                      :title="queueSummary ? `传输记录：${queueSummary}` : '传输记录'"
                      @click="toggleQueue">
                <span class="queue-led" :class="{ idle: !runningCount && !pendingCount }"></span>
                传输记录
                <span class="queue-badge">{{ transfers.length }}</span>
                <span v-if="queueSummary" class="queue-summary">{{ queueSummary }}</span>
              </button>
            </div>
          </div>

          <!-- 主体：左=远程目录树，右=文件列表（本机栏开启时插在中间） -->
          <div ref="sftpMainEl" class="sftp-main" :class="{ splitting: isSplitting || isTreeSplitting }"
               :style="{ '--lr': sftpLocalRatio, '--lrw': `calc(${sftpTreeWidth}px + (100% - ${sftpTreeWidth}px) * ${sftpLocalRatio})` }">
            <!-- 远程目录树：懒加载，只列目录；点行同时切右侧列表并展开该层 -->
            <div class="file-tree" :style="{ flex: `0 0 ${sftpTreeWidth}px` }">
              <div class="tree-head">
                <span>目录</span>
                <button class="tree-refresh" title="重新加载已展开的目录" :disabled="!connected"
                        @click="reloadTree">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M21 12a9 9 0 11-3-6.7L21 8"/><path d="M21 3v5h-5"/>
                  </svg>
                </button>
              </div>
              <div class="tree-scroll">
                <div v-if="!connected" class="tree-empty">未连接到远程主机</div>
                <div
                  v-for="r in treeRows"
                  :key="r.path"
                  class="tree-row"
                  :class="{
                    active: r.path === remotePath,
                    failed: r.failed,
                    dragging: draggingTreePath === r.path,
                    'drop-into': isDropTarget(r.path),
                  }"
                  :style="{ paddingLeft: `${3 + r.depth * 11}px` }"
                  :title="r.path"
                  :data-drop-dir="r.path"
                  data-drop-side="remote"
                  @click="onTreeRowClick(r)"
                  @mousedown="onTreeMouseDown(r, $event)"
                >
                  <button
                    class="tree-twisty"
                    :class="{ open: r.expanded, loading: r.loading }"
                    :title="r.loading ? '加载中…' : r.expanded ? '收起' : '展开'"
                    @click.stop="toggleTree(r.path)"
                  ><svg v-if="!r.loading" viewBox="0 0 16 16"><path d="M6 4l4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg><span v-else class="tree-spin"></span></button>
                  <svg class="tree-icon" viewBox="0 0 24 24">
                    <defs>
                      <linearGradient id="rk-folder-back" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#E8B34A"/><stop offset="1" stop-color="#C98F22"/></linearGradient>
                      <linearGradient id="rk-folder-front" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#FFE9A8"/><stop offset=".55" stop-color="#F8CB4C"/><stop offset="1" stop-color="#EEA82E"/></linearGradient>
                    </defs>
                    <g stroke="#9C6F14" stroke-width=".7" stroke-linejoin="round">
                      <path d="M2.8 6.4c0-1 .8-1.7 1.8-1.7h4.5l2.2 2.6h9.5c1 0 1.8.8 1.8 1.8v1.6H2.8z" fill="url(#rk-folder-back)"/>
                      <path d="M3.4 9.6h17.2l-1.1 8.8c-.1 1-.9 1.7-1.9 1.7H6.4c-1 0-1.8-.7-1.9-1.7z" fill="url(#rk-folder-front)"/>
                    </g>
                  </svg>
                  <span class="tree-name">{{ r.path === '/' ? '/' : r.name }}</span>
                </div>
              </div>
            </div>
            <!-- 树宽分割线：拖拽调宽，双击恢复默认（宽度持久化在 store.sftpTreeWidth） -->
            <div class="tree-divider" :class="{ dragging: isTreeSplitting }"
                 :style="{ left: `${sftpTreeWidth}px` }"
                 title="拖拽调整目录树宽度，双击恢复默认"
                 @mousedown="startTreeDrag"
                 @dblclick="onTreeDblClick"></div>
            <!-- 本地 -->
            <div v-if="showLocalPane" class="pane local"
                 :style="{ flex: `0 0 calc((100% - ${sftpTreeWidth}px) * ${sftpLocalRatio})`, ...colPaneStyle() }">
              <div class="pane-header">
                <span class="pane-tag">本地</span>
                <div class="pane-path">
                  <template v-for="(c, i) in crumbs(localPath)" :key="c.path">
                    <span v-if="i" class="sep">/</span>
                    <span class="crumb" @click="gotoCrumb('local', c.path)">{{ c.label }}</span>
                  </template>
                </div>
                <button class="pane-btn" title="上一级" @click="goUp('local')">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M19 12H5M12 19l-7-7 7-7"/>
                  </svg>
                </button>
                <button class="pane-btn" title="刷新" :disabled="localLoading" @click="loadLocal(localPath)">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M21 12a9 9 0 11-3-6.7L21 8"/><path d="M21 3v5h-5"/>
                  </svg>
                </button>
                <button class="pane-btn" title="新建文件夹" @click="startEdit('local', 'mkdir')">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2-2z"/>
                    <path d="M12 11v5M9.5 13.5h5" stroke-width="2.2"/>
                  </svg>
                </button>
                <!-- 导航区 | 传输区 -->
                <span class="sep"></span>
                <button class="pane-btn transfer-btn" :class="{ ready: localSel.length }"
                        :title="localSel.length ? `上传选中的 ${localSel.length} 个文件到远程` : '先在列表中选择文件'"
                        :disabled="!localSel.length"
                        @click="onUpload">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M12 19V5M5 12l7-7 7 7"/>
                  </svg>
                </button>
              </div>
              <div v-if="sftpViewMode==='list'" class="list-header">
                <div class="lh-name" :class="{ sorted: localSort.key==='name', asc: localSort.dir===1, desc: localSort.dir===-1 }" @click="changeSort('local','name')">文件名<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'name', 'size')" @click.stop="() => {}"></i></div>
                <div class="lh-size" :class="{ sorted: localSort.key==='size' }" @click="changeSort('local','size')">大小<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'size', 'kind')" @click.stop="() => {}"></i></div>
                <div class="lh-kind">类型<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'kind', 'time')" @click.stop="() => {}"></i></div>
                <div class="lh-time" :class="{ sorted: localSort.key==='mtime' }" @click="changeSort('local','mtime')">修改时间<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'time', 'perm')" @click.stop="() => {}"></i></div>
                <div class="lh-perm">权限<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'perm', 'user')" @click.stop="() => {}"></i></div>
                <div class="lh-user">用户<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'user', 'group')" @click.stop="() => {}"></i></div>
                <div class="lh-group">用户组</div>
              </div>
              <div class="pane-list" @contextmenu="onBlankContext($event, 'local')">
                <div v-if="!localEntries.length && !(edit && edit.side==='local' && edit.kind!=='rename')" class="pane-empty">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2-2z"/>
                  </svg>
                  <div>{{ localLoading ? '加载中…' : '此文件夹为空' }}</div>
                </div>
                <template v-else-if="sftpViewMode==='list'">
                  <div
                    v-for="e in localEntries"
                    :key="e.name"
                    class="row"
                    :class="{
                      dir: e.type==='dir',
                      selected: localSelected.has(e.name),
                      dragging: isDraggingEntry('local', e.name),
                      'drop-into': isDropTarget(entryPath('local', e)),
                    }"
                    :data-drop-dir="e.type==='dir' ? entryPath('local', e) : null"
                    data-drop-side="local"
                    @click="onRowClick('local', e, $event)"
                    @dblclick="onRowDblClick('local', e)"
                    @contextmenu.stop="onRowContext($event, 'local', e)"
                    @mousedown="onRowMouseDown('local', e, $event)"
                  >
                    <div class="row-name">
                      <FileIcon :dir="e.type==='dir'" />
                      <!-- 重命名：原位行内编辑；其它情况纯文本 -->
                      <input v-if="edit && edit.side==='local' && edit.kind==='rename' && edit.origName===e.name"
                             ref="editInput" v-model="editName" class="rename-input"
                             @keydown.enter.prevent="confirmEdit"
                             @keydown.esc.prevent="cancelEdit"
                             @blur="confirmEdit" />
                      <span v-else class="row-text">{{ e.name }}</span>
                      <svg v-if="e.isSymlink" class="link-badge" viewBox="0 0 16 16" title="符号链接">
                        <path d="M4.5 11.5 11.5 4.5M6.5 4.5h5v5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
                      </svg>
                    </div>
                    <div class="row-size">{{ e.type==='dir' ? '—' : fmtSize(e.size) }}</div>
                    <div class="row-kind">{{ kindLabel(e) }}</div>
                    <div class="row-time">{{ e.mtime }}</div>
                    <div class="row-perm">{{ e.perm }}</div>
                    <div class="row-user">{{ e.ownerUser }}</div>
                    <div class="row-group">{{ e.ownerGroup }}</div>
                  </div>
                  <!-- 新建文件夹/文件编辑行（列表底部，不隐藏已有文件） -->
                  <div v-if="edit && edit.side==='local' && (edit.kind==='mkdir' || edit.kind==='mkfile')"
                       class="row mkdir-row">
                    <div class="row-name">
                      <FileIcon :dir="edit.kind==='mkdir'" />
                      <input ref="editInput" v-model="editName" class="mkdir-input"
                             :placeholder="edit.kind==='mkdir' ? '输入文件夹名，回车确认' : '输入文件名，回车确认'"
                             @keydown.enter.prevent="confirmEdit"
                             @keydown.esc.prevent="cancelEdit"
                             @blur="confirmEdit" />
                    </div>
                  </div>
                </template>
                <!-- 网格视图：大图标 + 名称在下，选择/双击/右键与列表行同一套交互 -->
                <div v-else class="pane-grid">
                  <div
                    v-for="e in localEntries"
                    :key="e.name"
                    class="grid-cell"
                    :class="{
                      selected: localSelected.has(e.name),
                      dragging: isDraggingEntry('local', e.name),
                      'drop-into': isDropTarget(entryPath('local', e)),
                    }"
                    :title="e.name"
                    :data-drop-dir="e.type==='dir' ? entryPath('local', e) : null"
                    data-drop-side="local"
                    @click="onRowClick('local', e, $event)"
                    @dblclick="onRowDblClick('local', e)"
                    @contextmenu.stop="onRowContext($event, 'local', e)"
                    @mousedown="onRowMouseDown('local', e, $event)"
                  >
                    <div class="grid-icon-wrap">
                      <FileIcon :dir="e.type==='dir'" />
                      <svg v-if="e.isSymlink" class="grid-link" viewBox="0 0 16 16" title="符号链接">
                        <circle class="grid-link-bg" cx="8" cy="8" r="7"/>
                        <path class="grid-link-arrow" d="M5.6 10.4 10.4 5.6M6.6 5.6h3.8v3.8" fill="none" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>
                      </svg>
                    </div>
                    <input v-if="edit && edit.side==='local' && edit.kind==='rename' && edit.origName===e.name"
                           ref="editInput" v-model="editName" class="rename-input grid-edit-input"
                           @keydown.enter.prevent="confirmEdit"
                           @keydown.esc.prevent="cancelEdit"
                           @blur="confirmEdit" />
                    <span v-else class="grid-name">{{ e.name }}</span>
                  </div>
                  <div v-if="edit && edit.side==='local' && (edit.kind==='mkdir' || edit.kind==='mkfile')"
                       class="grid-cell">
                    <FileIcon :dir="edit.kind==='mkdir'" />
                    <input ref="editInput" v-model="editName" class="mkdir-input grid-edit-input"
                           :placeholder="edit.kind==='mkdir' ? '输入文件夹名，回车确认' : '输入文件名，回车确认'"
                           @keydown.enter.prevent="confirmEdit"
                           @keydown.esc.prevent="cancelEdit"
                           @blur="confirmEdit" />
                  </div>
                </div>
              </div>
              <div class="pane-stats">
                <b>{{ localEntries.filter(e=>e.type==='dir').length }}</b> 目录 /
                <b>{{ localEntries.filter(e=>e.type==='file').length }}</b> 文件
                <template v-if="localSelected.size"> · 选中 {{ localSelected.size }}</template>
              </div>
            </div>

            <!-- 远程：导航（路径条/上一级/新建/上传下载）统一在顶栏，这里只有表头与列表 -->
            <div class="pane remote" :style="colPaneStyle()">
              <div v-if="sftpViewMode==='list'" class="list-header">
                <div class="lh-name" :class="{ sorted: remoteSort.key==='name', asc: remoteSort.dir===1, desc: remoteSort.dir===-1 }" @click="changeSort('remote','name')">文件名<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'name', 'size')" @click.stop="() => {}"></i></div>
                <div class="lh-size" :class="{ sorted: remoteSort.key==='size' }" @click="changeSort('remote','size')">大小<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'size', 'kind')" @click.stop="() => {}"></i></div>
                <div class="lh-kind">类型<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'kind', 'time')" @click.stop="() => {}"></i></div>
                <div class="lh-time" :class="{ sorted: remoteSort.key==='mtime' }" @click="changeSort('remote','mtime')">修改时间<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'time', 'perm')" @click.stop="() => {}"></i></div>
                <div class="lh-perm">权限<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'perm', 'user')" @click.stop="() => {}"></i></div>
                <div class="lh-user">用户<i class="lh-grip" title="拖动调整列宽" @mousedown="startColResize($event, 'user', 'group')" @click.stop="() => {}"></i></div>
                <div class="lh-group">用户组</div>
              </div>
              <div class="pane-list" @contextmenu="onBlankContext($event, 'remote')">
                <div v-if="!remoteEntries.length && !(edit && edit.side==='remote' && edit.kind!=='rename')" class="pane-empty">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"
                       stroke-linecap="round" stroke-linejoin="round">
                    <path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8l-2-2z"/>
                  </svg>
                  <div>{{ !connected ? '未连接到远程主机' : remoteLoading ? '加载中…' : '此文件夹为空' }}</div>
                </div>
                <template v-else-if="sftpViewMode==='list'">
                  <div
                    v-for="e in remoteEntries"
                    :key="e.name"
                    class="row"
                    :class="{
                      dir: e.type==='dir',
                      selected: remoteSelected.has(e.name),
                      dragging: isDraggingEntry('remote', e.name),
                      'drop-into': isDropTarget(entryPath('remote', e)),
                    }"
                    :data-drop-dir="e.type==='dir' ? entryPath('remote', e) : null"
                    data-drop-side="remote"
                    @click="onRowClick('remote', e, $event)"
                    @dblclick="onRowDblClick('remote', e)"
                    @contextmenu.stop="onRowContext($event, 'remote', e)"
                    @mousedown="onRowMouseDown('remote', e, $event)"
                  >
                    <div class="row-name">
                      <FileIcon :dir="e.type==='dir'" />
                      <input v-if="edit && edit.side==='remote' && edit.kind==='rename' && edit.origName===e.name"
                             ref="editInput" v-model="editName" class="rename-input"
                             @keydown.enter.prevent="confirmEdit"
                             @keydown.esc.prevent="cancelEdit"
                             @blur="confirmEdit" />
                      <span v-else class="row-text">{{ e.name }}</span>
                      <svg v-if="e.isSymlink" class="link-badge" viewBox="0 0 16 16" title="符号链接">
                        <path d="M4.5 11.5 11.5 4.5M6.5 4.5h5v5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
                      </svg>
                    </div>
                    <div class="row-size">{{ e.type==='dir' ? '—' : fmtSize(e.size) }}</div>
                    <div class="row-kind">{{ kindLabel(e) }}</div>
                    <div class="row-time">{{ e.mtime }}</div>
                    <div class="row-perm">{{ e.perm }}</div>
                    <div class="row-user">{{ e.ownerUser }}</div>
                    <div class="row-group">{{ e.ownerGroup }}</div>
                  </div>
                  <!-- 新建文件夹/文件编辑行（列表底部，不隐藏已有文件） -->
                  <div v-if="edit && edit.side==='remote' && (edit.kind==='mkdir' || edit.kind==='mkfile')"
                       class="row mkdir-row">
                    <div class="row-name">
                      <FileIcon :dir="edit.kind==='mkdir'" />
                      <input ref="editInput" v-model="editName" class="mkdir-input"
                             :placeholder="edit.kind==='mkdir' ? '输入文件夹名，回车确认' : '输入文件名，回车确认'"
                             @keydown.enter.prevent="confirmEdit"
                             @keydown.esc.prevent="cancelEdit"
                             @blur="confirmEdit" />
                    </div>
                  </div>
                </template>
                <!-- 网格视图：大图标 + 名称在下，选择/双击/右键与列表行同一套交互 -->
                <div v-else class="pane-grid">
                  <div
                    v-for="e in remoteEntries"
                    :key="e.name"
                    class="grid-cell"
                    :class="{
                      selected: remoteSelected.has(e.name),
                      dragging: isDraggingEntry('remote', e.name),
                      'drop-into': isDropTarget(entryPath('remote', e)),
                    }"
                    :title="e.name"
                    :data-drop-dir="e.type==='dir' ? entryPath('remote', e) : null"
                    data-drop-side="remote"
                    @click="onRowClick('remote', e, $event)"
                    @dblclick="onRowDblClick('remote', e)"
                    @contextmenu.stop="onRowContext($event, 'remote', e)"
                    @mousedown="onRowMouseDown('remote', e, $event)"
                  >
                    <div class="grid-icon-wrap">
                      <FileIcon :dir="e.type==='dir'" />
                      <svg v-if="e.isSymlink" class="grid-link" viewBox="0 0 16 16" title="符号链接">
                        <circle class="grid-link-bg" cx="8" cy="8" r="7"/>
                        <path class="grid-link-arrow" d="M5.6 10.4 10.4 5.6M6.6 5.6h3.8v3.8" fill="none" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>
                      </svg>
                    </div>
                    <input v-if="edit && edit.side==='remote' && edit.kind==='rename' && edit.origName===e.name"
                           ref="editInput" v-model="editName" class="rename-input grid-edit-input"
                           @keydown.enter.prevent="confirmEdit"
                           @keydown.esc.prevent="cancelEdit"
                           @blur="confirmEdit" />
                    <span v-else class="grid-name">{{ e.name }}</span>
                  </div>
                  <div v-if="edit && edit.side==='remote' && (edit.kind==='mkdir' || edit.kind==='mkfile')"
                       class="grid-cell">
                    <FileIcon :dir="edit.kind==='mkdir'" />
                    <input ref="editInput" v-model="editName" class="mkdir-input grid-edit-input"
                           :placeholder="edit.kind==='mkdir' ? '输入文件夹名，回车确认' : '输入文件名，回车确认'"
                           @keydown.enter.prevent="confirmEdit"
                           @keydown.esc.prevent="cancelEdit"
                           @blur="confirmEdit" />
                  </div>
                </div>
              </div>
              <div class="pane-stats">
                <b>{{ remoteEntries.filter(e=>e.type==='dir').length }}</b> 目录 /
                <b>{{ remoteEntries.filter(e=>e.type==='file').length }}</b> 文件
                <template v-if="remoteSelected.size"> · 选中 {{ remoteSelected.size }}</template>
              </div>
            </div>

            <!-- 分割线：绝对定位，不占用 flex 空间，hover/拖拽高亮，双击均分（本机栏隐藏时无从调整） -->
            <div v-if="showLocalPane" class="pane-divider" :class="{ dragging: isSplitting }"
                 title="拖拽调整宽度，双击恢复均分"
                 @mousedown="startSplitDrag"
                 @dblclick="onSplitDblClick">
              <div class="pane-divider-grip"></div>
            </div>
            <!-- 拖拽上传提示层：落点固定是「远端当前目录」，所以整块文件区都是接受区，
                 只在正拖着文件时出现，不影响平时布局与命中 -->
            <div v-if="dropHint" class="drop-hint">
              <div class="drop-hint-card">
                <span class="drop-hint-title">松开即上传（文件与文件夹，可多选）</span>
                <span class="drop-hint-path">{{ remotePath }}</span>
              </div>
            </div>
          </div>

          <!-- 传输记录浮层：锚在顶栏按钮正下方，覆盖文件区右上角，关闭后不占任何空间。
               头部只留批量操作，收起/展开改由顶栏按钮与右上角 ✕ 控制 -->
          <div v-show="queueOpen" class="queue-pop">
            <!-- 头部：指示灯 + 标题 + 总数；右侧 全部暂停 / 全部继续 / 清空 / 关闭 -->
            <div class="queue-head">
              <span class="queue-led" :class="{ idle: !runningCount && !pendingCount }"></span>
              <span class="queue-title">传输记录</span>
              <span class="queue-badge">{{ transfers.length }}</span>
              <span class="spacer"></span>
              <button class="queue-act" title="全部暂停"
                      :disabled="!runningCount && !pendingCount" @click="pauseAllTasks">
                <svg viewBox="0 0 16 16" fill="none" stroke="currentColor"
                     stroke-width="1.8" stroke-linecap="round">
                  <path d="M6 3.4v9.2"/><path d="M10 3.4v9.2"/>
                </svg>
              </button>
              <button class="queue-act" title="全部继续"
                      :disabled="!pausedCount" @click="resumeAllTasks">
                <svg viewBox="0 0 16 16" fill="currentColor">
                  <path d="M5.6 3.4 12.1 8l-6.5 4.6z"/>
                </svg>
              </button>
              <button class="queue-act danger" title="全部取消（批量下载/上传可一键中断）"
                      :disabled="!runningCount && !pendingCount && !pausedCount" @click="cancelAllTasks">
                <svg viewBox="0 0 16 16" fill="none" stroke="currentColor"
                     stroke-width="1.8" stroke-linecap="round">
                  <path d="M4 4l8 8M12 4l-8 8"/>
                </svg>
              </button>
              <span class="queue-sep"></span>
              <button class="queue-clear" title="清空已完成"
                      :disabled="!successCount" @click="clearDoneTasks">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M4 7h16M9 7V4h6v3M6.5 7l.8 13h9.4l.8-13M10 11v5M14 11v5"/>
                </svg>
              </button>
              <button class="queue-close" title="关闭 (Esc)" @click="queueOpen = false">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                     stroke-linecap="round" stroke-linejoin="round">
                  <path d="M18 6 6 18M6 6l12 12"/>
                </svg>
              </button>
            </div>
            <!-- 筛选标签 -->
            <div class="queue-tabs">
              <button v-for="f in ([
                { k: 'all', label: '全部' },
                { k: 'up', label: '上传' },
                { k: 'down', label: '下载' },
                { k: 'done', label: '已完成' },
              ] as const)" :key="f.k" class="q-tab"
                      :class="{ active: queueFilter === f.k }"
                      @click="queueFilter = f.k">{{ f.label }}</button>
            </div>
            <!-- 任务列表 -->
            <div class="queue-list">
              <div v-if="!transfers.length" class="queue-empty">暂无传输任务</div>
              <div v-for="t in filteredTransfers" :key="t.id"
                   class="sftp-task"
                   :class="[t.dir === 'up' ? 'upload' : 'download', t.status]">
                <div class="task-row">
                  <span class="task-twist-space"></span>
                  <!-- 方向图标 -->
                  <span class="task-ico">
                    <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2"
                         stroke-linecap="round" stroke-linejoin="round">
                      <path v-if="t.dir==='up'" d="M8 12.6V3.4M3.9 7.5L8 3.4l4.1 4.1"/>
                      <path v-else d="M8 3.4v9.2M3.9 8.5L8 12.6l4.1-4.1"/>
                    </svg>
                  </span>
                  <!-- 主体：名称 / 进度条 / 字节·速率·备注 -->
                  <span class="task-body">
                    <span class="task-name">{{ taskName(t) }}</span>
                    <span class="track"><i class="fill" :style="{ width: Math.min(100, t.pct) + '%' }"></i></span>
                    <span class="task-sub">
                      <span class="bytes">{{ bytesText(t) }}</span>
                      <span v-if="rateText(t)" class="rate">{{ rateText(t) }}</span>
                      <span v-if="noteText(t)" class="note">{{ noteText(t) }}</span>
                    </span>
                  </span>
                  <!-- 状态 + 操作（图标保持不变，按状态显隐） -->
                  <span class="acts">
                    <span class="task-state">{{ stateText(t) }}</span>
                    <!-- 暂停：等待 / 传输中 -->
                    <button v-if="t.status === 'pending' || t.status === 'running'"
                            class="task-abtn" title="暂停" @click="pauseTask(t)">
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8"
                           stroke-linecap="round">
                        <path d="M6 3.4v9.2"/><path d="M10 3.4v9.2"/>
                      </svg>
                    </button>
                    <!-- 继续：已暂停 -->
                    <button v-if="t.status === 'paused'" class="task-abtn" title="继续"
                            @click="resumeTask(t)">
                      <svg viewBox="0 0 16 16" fill="currentColor">
                        <path d="M5.6 3.4 12.1 8l-6.5 4.6z"/>
                      </svg>
                    </button>
                    <!-- 重试：失败 -->
                    <button v-if="t.status === 'error'" class="task-abtn" title="重试"
                            @click="retryTask(t)">
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6"
                           stroke-linecap="round" stroke-linejoin="round">
                        <path d="M13.1 8a5.1 5.1 0 1 1-1.6-3.7"/><path d="M13.1 2.7v3.1H10"/>
                      </svg>
                    </button>
                    <!-- 打开目录：完成（上传→远程 / 下载→本地） -->
                    <button v-if="t.status === 'success'" class="task-abtn" title="打开目录"
                            @click="openTaskDir(t)">
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"
                           stroke-linecap="round" stroke-linejoin="round">
                        <path d="M2.3 4.6a1 1 0 0 1 1-1h2.5l1.3 1.6h5.6a1 1 0 0 1 1 1v5.8a1 1 0 0 1-1 1H3.3a1 1 0 0 1-1-1z"/>
                      </svg>
                    </button>
                    <!-- 取消：未完成任务 -->
                    <button v-if="t.status !== 'success'" class="task-x" title="取消传输"
                            @click="removeTask(t)">
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8"
                           stroke-linecap="round">
                        <path d="M4.3 4.3l7.4 7.4M11.7 4.3l-7.4 7.4"/>
                      </svg>
                    </button>
                    <!-- 清除：已完成记录 -->
                    <button v-else class="task-x" title="清除记录" @click="removeTask(t)">
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"
                           stroke-linecap="round" stroke-linejoin="round">
                        <path d="M3 4.4h10"/><path d="M6.4 4.4V3.2h3.2v1.2"/>
                        <path d="M4.4 4.4l.6 8a1 1 0 0 0 1 .9h4a1 1 0 0 0 1-.9l.6-8"/>
                      </svg>
                    </button>
                  </span>
                </div>
              </div>
            </div>
          </div>

          <!-- 批量删除进度：多项删除或单项耗时超过 250ms 才出现，不占布局、不挡文件列表操作 -->
          <div v-if="delVisible && delJob" class="del-pop" role="status" aria-live="polite">
            <div class="del-head">
              <span class="del-title">
                {{ delJob.total > 1 ? `正在删除 ${delJob.total} 项` : '正在删除' }}
              </span>
              <span class="del-count">{{ delJob.done }} / {{ delJob.total }}</span>
              <span class="spacer"></span>
              <button
                v-if="delJob.total > 1"
                class="del-stop"
                :disabled="delStopping"
                :title="delStopping ? '删完当前项后停止' : '删完当前项后停止，已删的不会回来'"
                @click="stopDelete"
              >{{ delStopping ? '停止中…' : '停止' }}</button>
            </div>
            <span
              class="track del-track" role="progressbar"
              :aria-valuenow="delPct" aria-valuemin="0" aria-valuemax="100"
              aria-label="删除进度"
            ><i class="fill" :style="{ width: delPct + '%' }"></i></span>
            <div class="del-name" :title="delJob.current">{{ delJob.current }}</div>
          </div>

          <!-- 拖动移动时跟随光标的提示：自己实现的拖拽没有系统拖影，靠它表明「正在搬这几项」 -->
          <div
            v-if="dragGhost"
            class="drag-ghost"
            :style="{ left: `${dragGhost.x + 14}px`, top: `${dragGhost.y + 12}px` }"
          >{{ dragGhost.label }}</div>

        </div>
      </div>

      <!-- SSH 运行日志 -->
      <div class="dock-pane" :class="{ show: activeTab === 'log' }">
        <div class="log-bar">
          <button
            v-for="f in LEVEL_FILTERS"
            :key="f.key"
            class="log-filter"
            :class="{ active: levelFilter === f.key }"
            @click="levelFilter = f.key"
          >
            {{ f.label }}
            <span class="cnt">{{ f.key === 'ALL' ? logs.length : levelCounts[f.key] }}</span>
          </button>

          <span class="spacer"></span>

          <button class="mini-ico" :class="{ active: searchVisible }" :title="`搜索日志 (${fmtCombo(savedSettings['key.find'])})`"
                  @click="openSearch">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <circle cx="11" cy="11" r="7"></circle>
              <line x1="21" y1="21" x2="16.65" y2="16.65"></line>
            </svg>
          </button>
          <button class="mini-ico" :class="{ active: autoScroll }"
                  :title="autoScroll ? '自动跟随最新日志（点击暂停）' : '已暂停跟随（点击回到底部）'"
                  @click="toggleAutoScroll">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <polyline points="7 13 12 18 17 13"></polyline>
              <polyline points="7 6 12 11 17 6"></polyline>
            </svg>
          </button>
          <button class="mini-ico" :class="{ active: logWrap }"
                  :title="logWrap ? '自动换行（点击关闭，长行横向滚动）' : '自动换行已关闭（点击开启）'"
                  @click="logWrap = !logWrap">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <line x1="3" y1="7" x2="21" y2="7"></line>
              <path d="M3 12h12.5a2.5 2.5 0 0 1 0 5H11"></path>
              <polyline points="8.5 14 6 17 8.5 20"></polyline>
              <line x1="3" y1="21" x2="14" y2="21"></line>
            </svg>
          </button>
          <button class="mini-ico" title="打开日志目录" @click="revealLogDir">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path>
            </svg>
          </button>
          <button class="mini-ico" title="清空日志（仅清内存缓冲，磁盘文件保留）" @click="clearLogs">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
                 stroke-linecap="round" stroke-linejoin="round">
              <polyline points="3 6 5 6 21 6"></polyline>
              <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"></path>
              <line x1="10" y1="11" x2="10" y2="17"></line>
              <line x1="14" y1="11" x2="14" y2="17"></line>
            </svg>
          </button>
        </div>

        <div v-show="searchVisible" class="log-search">
          <svg class="ls-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
               stroke-linecap="round" stroke-linejoin="round">
            <circle cx="11" cy="11" r="7"></circle>
            <line x1="21" y1="21" x2="16.65" y2="16.65"></line>
          </svg>
          <input
            ref="searchInputEl"
            v-model="keyword"
            class="ls-input"
            :class="{ nomatch: searchActive && !matchIds.length }"
            type="text"
            placeholder="搜索日志内容…"
            @keydown.enter.exact.prevent="gotoMatch(1)"
            @keydown.shift.enter.prevent="gotoMatch(-1)"
            @keydown.esc.prevent="closeSearch"
          >
          <span class="ls-count" :class="{ zero: searchActive && !matchIds.length }">
            <template v-if="searchActive">
              {{ matchIds.length ? currentMatchIdx + 1 : 0 }} / {{ matchIds.length }}
            </template>
          </span>
          <button class="ls-btn" :class="{ on: caseSensitive }" title="区分大小写"
                  @click="caseSensitive = !caseSensitive">Aa</button>
          <button class="ls-btn" title="上一个匹配 (Shift+Enter)" @click="gotoMatch(-1)">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"
                 stroke-linecap="round" stroke-linejoin="round">
              <polyline points="18 15 12 9 6 15"></polyline>
            </svg>
          </button>
          <button class="ls-btn" title="下一个匹配 (Enter)" @click="gotoMatch(1)">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"
                 stroke-linecap="round" stroke-linejoin="round">
              <polyline points="6 9 12 15 18 9"></polyline>
            </svg>
          </button>
          <button class="ls-btn" title="关闭 (Esc)" @click="closeSearch">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"
                 stroke-linecap="round" stroke-linejoin="round">
              <line x1="18" y1="6" x2="6" y2="18"></line>
              <line x1="6" y1="6" x2="18" y2="18"></line>
            </svg>
          </button>
        </div>

        <div ref="logListEl" class="log-list" :class="{ nowrap: !logWrap }" @scroll="onLogScroll">
          <div v-if="!savedSettings.logCollect" class="log-empty">日志采集已关闭（设置 → 日志 → 日志采集）</div>
          <div v-else-if="!filteredLogs.length" class="log-empty">暂无日志</div>
          <template v-else>
          <div
            v-for="l in filteredLogs"
            :key="l.id"
            class="log-row"
            :class="[l.level, {
              'match-current': searchActive && l.id === currentMatchId,
            }]"
          >
            <span class="log-time">{{ l.time }}</span>
            <span class="log-level">{{ l.level }}</span>
            <span class="log-msg">
              <template v-for="(seg, i) in highlightParts(l.msg)" :key="i">
                <mark v-if="seg.hit" class="log-hit"
                      :class="{ current: l.id === currentMatchId }">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
          </div>
          </template>
        </div>
      </div>

      <!-- 端口转发（规则启停与运行态观测；规则编辑在主机配置面板） -->
      <div class="dock-pane" :class="{ show: activeTab === 'tunnel' }">
        <TunnelPane />
      </div>
    </div>

    <!-- 右键菜单（Teleport 到 body，定位与键盘导航由组件内部完成） -->
    <ContextMenu v-model:visible="menuVisible" :x="menuX" :y="menuY" :items="menuItems" />

    <!-- 修改文件权限（远端栏右键 → 修改权限） -->
    <PermModal v-model:visible="permVisible" :entry="permModalEntry" :busy="permBusy" @apply="applyPerm" />
  </section>
</template>
