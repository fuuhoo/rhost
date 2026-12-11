import { computed, ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import type { Host, StoredHost, ViewStyle } from '../types'
import { MOCK_HOSTS, STYLE_LABELS } from '../data/mockHosts'
import { isTauri } from '../lib/tauri'

/** 模块级单例状态；数据由后端 JSON 文件持久化，密码存系统钥匙串 */
export const hosts = ref<Host[]>([])
export const viewStyle = ref<ViewStyle>('list')
export const filter = ref('')
/** 分组筛选；空串表示全部分组 */
export const groupFilter = ref('')
/** 连接类型筛选；空串表示全部类型 */
export const connTypeFilter = ref<'' | 'ssh' | 'vnc' | 'rdp'>('')
export const showNewConn = ref(false)

/**
 * 连接类型归类：列表徽标与类型筛选共用同一套口径。
 *
 * 徽标只有 SSH / VNC / RDP 三种，其余类型（SFTP 等）一律归到 SSH 一类，
 * 筛选与徽标对不上会让人以为筛漏了。
 */
export function connTypeGroup(t?: string): 'ssh' | 'vnc' | 'rdp' {
  const v = (t || 'ssh').toLowerCase()
  return v === 'vnc' ? 'vnc' : v === 'rdp' ? 'rdp' : 'ssh'
}

/**
 * 主机列表排序：**按最后保存时间倒序**（最近添加/修改的排最前面）。
 *
 * 落盘时后端 `upsert_host` 会把 `updated_at` 刷成当前时间，所以这个字段就是
 * 「这台机器最后一次被添加或改动」的时间。新加的主机排在最前，翻旧记录时不用往下翻。
 *
 * 没有 updatedAt 的记录（浏览器 mock、尚未落盘的临时记录）按 0 处理，排在最后；
 * 时间完全相同（同一次批量导入、或同一毫秒内保存）时按 id 升序兜底，
 * 保证每次渲染顺序一致，不会出现两台机器来回跳位。
 *
 * 返回新数组，不改原数组（调用方大多拿的是 computed 的结果，不能就地改）。
 */
export function sortByRecency(list: Host[]): Host[] {
  return [...list].sort((a, b) => {
    const ta = a.updatedAt ?? 0
    const tb = b.updatedAt ?? 0
    if (ta !== tb) return tb - ta
    return a.id.localeCompare(b.id, 'zh-CN')
  })
}

/**
 * 已排序的主机列表。平铺视图（filtered）、分组视图（groupStats）与工作台右栏
 * 主机页签都从这里派生，三处顺序保证一致，切换视图时不会出现主机跳位。
 */
export const sortedHosts = computed(() => sortByRecency(hosts.value))

export const filtered = computed(() => {
  const q = filter.value.trim().toLowerCase()
  const g = groupFilter.value
  const t = connTypeFilter.value
  return sortedHosts.value.filter(h => {
    if (g && h.group !== g) return false
    if (t && connTypeGroup(h.connType) !== t) return false
    if (!q) return true
    return (
      h.id.toLowerCase().includes(q) ||
      h.ip.includes(q) ||
      h.user.toLowerCase().includes(q) ||
      h.os.toLowerCase().includes(q) ||
      h.tag.includes(q) ||
      h.group.includes(q)
    )
  })
})

export const styleLabel = computed(() => STYLE_LABELS[viewStyle.value])

export const filterInfo = computed(() => {
  const q = filter.value.trim()
  const g = groupFilter.value
  const t = connTypeFilter.value
  if (!q && !g && !t) return '无筛选'
  const parts = [`筛选出 ${filtered.value.length} 台主机`]
  if (t) parts.push(`类型「${t.toUpperCase()}」`)
  if (g) parts.push(`分组「${g}」`)
  if (q) parts.push(`关键词「${q}」`)
  return parts.join(' · ')
})

/* =========================================================
 *  前后端数据转换
 * ========================================================= */

/** 后端 StoredHost → 前端 Host（补齐运行时状态默认值） */
function storedToHost(s: StoredHost): Host {
  const extra = (s.extra ?? {}) as Record<string, unknown>
  return {
    id: s.id,
    connType: s.connType,
    user: s.user,
    ip: s.ip,
    port: s.port,
    os: s.os,
    color: s.color as Host['color'],
    label: s.label,
    tag: s.tag,
    status: 'idle',
    lat: null,
    cpu: '—',
    mem: '—',
    uptime: '—',
    group: s.group,
    keyPath: s.keyPath ?? undefined,
    // 最后保存时间：列表按它倒序（最近改动的排最前）
    updatedAt: s.updatedAt,
    tunnels: Array.isArray(extra.tunnels) ? (extra.tunnels as Host['tunnels']) : undefined,
    keepalive:
      typeof extra.keepalive === 'number' && extra.keepalive >= 0
        ? extra.keepalive
        : undefined,
    connectTimeout:
      typeof extra.connectTimeout === 'number' && extra.connectTimeout >= 0
        ? extra.connectTimeout
        : undefined,
    testTimeout:
      typeof extra.testTimeout === 'number' && extra.testTimeout >= 0
        ? extra.testTimeout
        : undefined,
    rdpColorDepth:
      typeof extra.rdpColorDepth === 'number' ? extra.rdpColorDepth : undefined,
    rdpLossy: typeof extra.rdpLossy === 'boolean' ? extra.rdpLossy : undefined,
    rdpScale: typeof extra.rdpScale === 'string' ? extra.rdpScale : undefined,
    rdpWidth: typeof extra.rdpWidth === 'number' ? extra.rdpWidth : undefined,
    rdpHeight: typeof extra.rdpHeight === 'number' ? extra.rdpHeight : undefined,
    rdpFollowSize:
      typeof extra.rdpFollowSize === 'boolean' ? extra.rdpFollowSize : undefined,
    rdpClipboard:
      typeof extra.rdpClipboard === 'boolean' ? extra.rdpClipboard : undefined,
    rdpRtt: typeof extra.rdpRtt === 'boolean' ? extra.rdpRtt : undefined,
    rdpAllMonitors:
      typeof extra.rdpAllMonitors === 'boolean' ? extra.rdpAllMonitors : undefined,
    // password 不入 JSON，连接时从钥匙串按需读取
  }
}

/** 前端 Host → 后端 StoredHost（剔除运行时状态与密码） */
function hostToStored(h: Host, connType: string): StoredHost {
  const extra: Record<string, unknown> = {}
  if (h.tunnels?.length) extra.tunnels = h.tunnels
  if (h.keepalive !== undefined) extra.keepalive = h.keepalive
  if (h.connectTimeout !== undefined) extra.connectTimeout = h.connectTimeout
  if (h.testTimeout !== undefined) extra.testTimeout = h.testTimeout
  if (h.rdpColorDepth !== undefined) extra.rdpColorDepth = h.rdpColorDepth
  if (h.rdpLossy !== undefined) extra.rdpLossy = h.rdpLossy
  if (h.rdpScale !== undefined) extra.rdpScale = h.rdpScale
  if (h.rdpWidth !== undefined) extra.rdpWidth = h.rdpWidth
  if (h.rdpHeight !== undefined) extra.rdpHeight = h.rdpHeight
  if (h.rdpFollowSize !== undefined) extra.rdpFollowSize = h.rdpFollowSize
  if (h.rdpClipboard !== undefined) extra.rdpClipboard = h.rdpClipboard
  if (h.rdpRtt !== undefined) extra.rdpRtt = h.rdpRtt
  if (h.rdpAllMonitors !== undefined) extra.rdpAllMonitors = h.rdpAllMonitors
  return {
    id: h.id,
    connType: h.connType ?? connType,
    user: h.user,
    ip: h.ip,
    port: h.port,
    os: h.os,
    color: h.color,
    label: h.label,
    tag: h.tag,
    group: h.group,
    keyPath: h.keyPath ?? null,
    extra,
    updatedAt: Date.now(),
  }
}

/* =========================================================
 *  持久化操作（Tauri 环境走后端，浏览器环境走内存 + MOCK）
 * ========================================================= */

/** 应用启动时调用：从后端 JSON 文件加载全部主机配置（密码不预加载，按需从钥匙串读取） */
export async function loadHosts() {
  if (!isTauri) {
    hosts.value = [...MOCK_HOSTS]
    return
  }
  try {
    const list = await invoke<StoredHost[]>('load_connections')
    hosts.value = list.map(storedToHost)
  } catch (e) {
    console.error('loadHosts 失败:', e)
    hosts.value = []
  }
}

export async function addHost(h: Host, connType = 'ssh') {
  // 连接类型写回主机对象：列表的协议徽标读的是 h.connType，缺了就会回退成 SSH
  // （新建 RDP / VNC 时徽标显示成 SSH，重启后从落盘记录读回来才又变对）
  h.connType = h.connType ?? connType
  // 后端 upsert_host 落盘时会把 updated_at 刷成当前时间；前端先补上同样的值，
  // 否则新主机在本次运行期间没有时间戳，列表排序会把它甩到最后面
  h.updatedAt = Date.now()
  hosts.value.push(h)
  if (!isTauri) return
  try {
    await invoke('save_connection', { host: hostToStored(h, connType) })
  } catch (e) {
    console.error('save_connection 失败:', e)
  }
}

/** 正在编辑的主机；非 null 时新建连接弹窗以编辑态打开 */
export const editingHost = ref<Host | null>(null)

export function openEdit(h: Host) {
  editingHost.value = h
  showNewConn.value = true
}

/** 按 id 局部更新主机，返回更新后的新对象（未找到返回 null）。
 *  若 patch 中包含 id 且与原 id 不同（改名），会先删除后端旧 id 的配置与钥匙串条目。 */
export async function updateHost(
  id: string,
  patch: Partial<Host>,
  connType = 'ssh',
): Promise<Host | null> {
  const idx = hosts.value.findIndex(h => h.id === id)
  if (idx === -1) return null
  const updated = { ...hosts.value[idx]!, ...patch }
  // 改过就是「最近改动」，刷新时间戳让它排到列表最前（与后端落盘后的 updated_at 一致）
  updated.updatedAt = Date.now()
  hosts.value[idx] = updated
  if (!isTauri) return updated
  try {
    // 改名：先清理后端旧 id 的配置与钥匙串条目，再保存新 id
    if (patch.id && patch.id !== id) {
      await invoke('delete_connection', { id }).catch(() => {})
    }
    await invoke('save_connection', { host: hostToStored(updated, connType) })
  } catch (e) {
    console.error('save_connection 失败:', e)
  }
  return updated
}

/** 连接探测到发行版后回写主机记录：就地改属性（保持会话持有同一对象），
 *  仅值变化时落盘；保存失败静默——下次连接会再写一次。 */
export function setHostOs(id: string, os: string) {
  const h = hosts.value.find(x => x.id === id)
  if (!h || !os || h.os === os) return
  h.os = os
  if (!isTauri) return
  // 这里会落盘（后端 updated_at 随之刷新），前端同步补上，免得下次启动列表顺序变了
  h.updatedAt = Date.now()
  void invoke('save_connection', { host: hostToStored(h, 'ssh') }).catch(() => {})
}

export async function removeHost(id: string) {
  const idx = hosts.value.findIndex(h => h.id === id)
  if (idx !== -1) hosts.value.splice(idx, 1)
  if (!isTauri) return
  try {
    await invoke('delete_connection', { id })
  } catch (e) {
    console.error('delete_connection 失败:', e)
  }
}
