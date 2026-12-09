<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { hosts, sortedHosts } from '../../stores/hosts'
import type { Host } from '../../types'
import { toast } from '../../composables/useToast'
import { confirmDialog } from '../../composables/useConfirm'
import { isTauri } from '../../lib/tauri'

/** 跳板路由（与后端 StoredJumpRoute 同构，serde camelCase） */
export interface JumpRoute {
  id: string
  targetId: string
  jumpId: string
  stopped: boolean
  viaShell: boolean
  relayPrelude: string
  relayCommand: string
}

/** 中继程序默认值：把跳板机的 stdin/stdout 接到目标 */
const DEFAULT_RELAY_COMMAND = 'nc %h %p'

/* =========================================================
 *  数据加载
 * ========================================================= */
const routes = ref<JumpRoute[]>([])
const loading = ref(false)
const error = ref('')
/** 列表搜索关键词（按目标 / 跳板主机的名称、地址、账号过滤） */
const query = ref('')

async function reload() {
  if (!isTauri) {
    error.value = '浏览器预览模式无法读写跳板路由，请在桌面端使用'
    routes.value = []
    return
  }
  loading.value = true
  error.value = ''
  try {
    routes.value = await invoke<JumpRoute[]>('load_jump_routes')
  } catch (e) {
    error.value = `加载跳板路由失败：${String(e)}`
    routes.value = []
  } finally {
    loading.value = false
  }
}

/* =========================================================
 *  主机查找与展示
 * ========================================================= */
function hostOf(id: string): Host | undefined {
  return hosts.value.find(h => h.id === id)
}
/** 主机展示名：主机名即 id（label 只是列表里的两字图标） */
function hostName(id: string): string {
  return hostOf(id)?.id ?? id
}
/** 主机地址串：账号@地址:端口 */
function hostAddr(id: string): string {
  const h = hostOf(id)
  if (!h) return '主机已删除'
  return `${h.user}@${h.ip}:${h.port}`
}
/** 主机是否已从主机表里消失（路由成了断链） */
function hostMissing(id: string): boolean {
  return !hostOf(id)
}

/* =========================================================
 *  按跳板机分组
 * ========================================================= */
interface RouteGroup {
  jumpId: string
  name: string
  addr: string
  routes: JumpRoute[]
}

/** 一条路由是否命中搜索词（目标与跳板两侧都参与匹配） */
function routeMatches(r: JumpRoute, q: string): boolean {
  const hay = [
    hostName(r.targetId), hostAddr(r.targetId),
    hostName(r.jumpId), hostAddr(r.jumpId),
  ].join(' ').toLowerCase()
  return hay.includes(q)
}

const groups = computed<RouteGroup[]>(() => {
  const q = query.value.trim().toLowerCase()
  const byJump = new Map<string, JumpRoute[]>()
  for (const r of routes.value) {
    if (q && !routeMatches(r, q)) continue
    const list = byJump.get(r.jumpId)
    if (list) list.push(r)
    else byJump.set(r.jumpId, [r])
  }
  return [...byJump.entries()]
    .map(([jumpId, rs]) => ({
      jumpId,
      name: hostName(jumpId),
      addr: hostAddr(jumpId),
      routes: rs,
    }))
    .sort((a, b) => a.name.localeCompare(b.name, 'zh-CN'))
})

/* =========================================================
 *  行操作：启停 / 编辑 / 删除
 * ========================================================= */
/** 启停：停用的路由保留配置，但新连接改走直连 */
async function onToggle(r: JumpRoute, ev: Event) {
  const el = ev.target as HTMLInputElement
  const stopped = !r.stopped
  el.checked = !stopped
  try {
    await invoke('save_jump_route', { route: { ...r, stopped } })
    r.stopped = stopped
    toast(stopped ? '路由已停用，新连接改走直连' : '路由已启用', 'info', 1800)
  } catch (e) {
    el.checked = !r.stopped // 落盘失败：把开关拨回原状态
    toast(`切换失败：${String(e)}`, 'warn', 2400)
  }
}

async function remove(r: JumpRoute) {
  const ok = await confirmDialog(
    `确定删除路由「${hostName(r.targetId)} → ${hostName(r.jumpId)}」？删除后该目标主机将直连。`,
    '删除跳板路由',
    { confirmText: '删除', cancelText: '取消', danger: true },
  )
  if (!ok) return
  try {
    await invoke('delete_jump_route', { id: r.id })
    routes.value = routes.value.filter(x => x.id !== r.id)
    toast('跳板路由已删除', 'ok')
  } catch (e) {
    toast(`删除失败：${String(e)}`, 'warn', 2400)
  }
}

/* =========================================================
 *  新增 / 编辑弹窗
 * ========================================================= */
interface RouteForm {
  id: string
  targetId: string
  jumpId: string
  /** 启用开关（与后端 stopped 取反） */
  enabled: boolean
  viaShell: boolean
  relayPrelude: string
  relayCommand: string
}

const formOpen = ref(false)
const saving = ref(false)
const form = ref<RouteForm>(blankForm())

function blankForm(): RouteForm {
  return {
    id: '',
    targetId: '',
    jumpId: '',
    enabled: true,
    viaShell: false,
    relayPrelude: '',
    relayCommand: DEFAULT_RELAY_COMMAND,
  }
}

function openCreate() {
  form.value = blankForm()
  closePickers()
  formOpen.value = true
}

function openEdit(r: JumpRoute) {
  form.value = {
    id: r.id,
    targetId: r.targetId,
    jumpId: r.jumpId,
    enabled: !r.stopped,
    viaShell: r.viaShell,
    relayPrelude: r.relayPrelude,
    relayCommand: r.relayCommand || DEFAULT_RELAY_COMMAND,
  }
  closePickers()
  formOpen.value = true
}

function closeForm() {
  formOpen.value = false
  closePickers()
}

/** 表单开关：enabled / viaShell */
function onFormToggle(key: 'enabled' | 'viaShell', ev: Event) {
  const el = ev.target as HTMLInputElement
  form.value[key] = el.checked
}

/** 新路由 id：优先用浏览器原生 UUID，缺失时退回自造（后端只按字符串配对） */
function newRouteId(): string {
  const c = globalThis.crypto
  if (c && typeof c.randomUUID === 'function') return c.randomUUID()
  return `r-${Date.now().toString(16)}-${Math.random().toString(16).slice(2, 10)}`
}

async function save() {
  const f = form.value
  if (!f.targetId) { toast('请选择目标主机', 'warn'); return }
  if (!f.jumpId) { toast('请选择跳板主机', 'warn'); return }
  if (f.targetId === f.jumpId) { toast('目标主机与跳板主机不能相同', 'warn'); return }
  const route: JumpRoute = {
    id: f.id || newRouteId(),
    targetId: f.targetId,
    jumpId: f.jumpId,
    stopped: !f.enabled,
    viaShell: f.viaShell,
    // 前置命令只在 shell 中继模式下有意义，其余情况存空串
    relayPrelude: f.viaShell ? f.relayPrelude.trim() : '',
    relayCommand: f.relayCommand.trim() || DEFAULT_RELAY_COMMAND,
  }
  saving.value = true
  try {
    await invoke('save_jump_route', { route })
    const wasEdit = !!f.id
    closeForm()
    toast(wasEdit ? '跳板路由已更新' : '跳板路由已创建', 'ok')
    await reload()
  } catch (e) {
    toast(`保存失败：${String(e)}`, 'warn', 2600)
  } finally {
    saving.value = false
  }
}

/* =========================================================
 *  主机下拉（可搜索）
 * ========================================================= */
type PickerKey = 'target' | 'jump'
const PICKER_KEYS: PickerKey[] = ['target', 'jump']

const pickerOpen = reactive<Record<PickerKey, boolean>>({ target: false, jump: false })
const pickerQuery = reactive<Record<PickerKey, string>>({ target: '', jump: '' })
const pickerCursor = reactive<Record<PickerKey, number>>({ target: 0, jump: 0 })
const searchEls = reactive<Record<PickerKey, HTMLInputElement | null>>({ target: null, jump: null })

/** 候选主机：按最近改动排序，关键词命中名称 / 地址 / 账号 / 分组 */
const pickerRows = computed<Record<PickerKey, Host[]>>(() => {
  const match = (q: string) => {
    const key = q.trim().toLowerCase()
    const list = sortedHosts.value
    if (!key) return list
    return list.filter(h =>
      [h.id, h.ip, h.user, h.group, h.tag, `${h.user}@${h.ip}`, `${h.ip}:${h.port}`]
        .some(s => (s || '').toLowerCase().includes(key)),
    )
  }
  return { target: match(pickerQuery.target), jump: match(pickerQuery.jump) }
})

function pickedHost(key: PickerKey): Host | undefined {
  const id = key === 'target' ? form.value.targetId : form.value.jumpId
  return hostOf(id)
}
function pickedName(key: PickerKey): string {
  return pickedHost(key)?.id ?? ''
}
function pickedAddr(key: PickerKey): string {
  const h = pickedHost(key)
  return h ? `${h.user}@${h.ip}:${h.port}` : ''
}

function closePickers() {
  pickerOpen.target = false
  pickerOpen.jump = false
}

function togglePicker(key: PickerKey) {
  const next = !pickerOpen[key]
  closePickers()
  pickerOpen[key] = next
  if (!next) return
  pickerQuery[key] = ''
  pickerCursor[key] = 0
  void nextTick(() => searchEls[key]?.focus())
}

/** 搜索框 ref：模板里用函数 ref 收集两个输入框实例 */
function setSearchEl(key: PickerKey, el: unknown) {
  searchEls[key] = el instanceof HTMLInputElement ? el : null
}

function selectHost(key: PickerKey, h: Host) {
  if (key === 'target') form.value.targetId = h.id
  else form.value.jumpId = h.id
  closePickers()
}

/** 下拉内键盘操作：↑↓ 移动、Enter 选中、Esc 收起 */
function onPickerKey(key: PickerKey, e: KeyboardEvent) {
  const rows = pickerRows.value[key]
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault()
    if (!rows.length) return
    const step = e.key === 'ArrowDown' ? 1 : -1
    pickerCursor[key] = (pickerCursor[key] + step + rows.length) % rows.length
    return
  }
  if (e.key === 'Enter') {
    e.preventDefault()
    const h = rows[pickerCursor[key]]
    if (h) selectHost(key, h)
    return
  }
  if (e.key === 'Escape') {
    e.preventDefault()
    closePickers()
  }
}

/* =========================================================
 *  全局交互：点外部收起下拉、Esc 关弹窗
 * ========================================================= */
function onDocMouseDown(e: MouseEvent) {
  if (!pickerOpen.target && !pickerOpen.jump) return
  const el = e.target as HTMLElement | null
  // 点在任一下拉内（含触发按钮）时不收起，由 togglePicker 自行处理
  if (el?.closest('.jrp-pick')) return
  closePickers()
}

function onDocKeydown(e: KeyboardEvent) {
  if (e.key !== 'Escape') return
  if (pickerOpen.target || pickerOpen.jump) {
    closePickers()
    return
  }
  if (formOpen.value) closeForm()
}

onMounted(() => {
  document.addEventListener('mousedown', onDocMouseDown, true)
  document.addEventListener('keydown', onDocKeydown)
  void reload()
})

onUnmounted(() => {
  document.removeEventListener('mousedown', onDocMouseDown, true)
  document.removeEventListener('keydown', onDocKeydown)
})

/** 供父组件调用：外部改完主机表后刷新路由视图 */
defineExpose({ reload })
</script>

<template>
  <div class="jrp-root">
    <div class="jrp-bar">
      <input
        v-model="query"
        class="jrp-input jrp-search"
        placeholder="搜索目标 / 跳板主机…"
        autocomplete="off"
        spellcheck="false"
      />
      <span class="spacer"></span>
      <span class="jrp-count">{{ routes.length }} 条路由</span>
      <button class="jrp-btn" :disabled="loading" @click="reload">刷新</button>
      <button class="jrp-btn primary" @click="openCreate">新建路由</button>
    </div>

    <div v-if="error" class="jrp-error">
      <span>{{ error }}</span>
      <button class="jrp-link" @click="reload">重试</button>
    </div>

    <div v-if="loading && !routes.length" class="jrp-empty">
      <p class="jrp-empty-title">加载中…</p>
    </div>

    <div v-else-if="!routes.length" class="jrp-empty">
      <p class="jrp-empty-title">还没有跳板路由</p>
      <p class="jrp-empty-hint">路由用于让目标主机经由跳板机连接；同一台跳板机可以挂多台目标。</p>
      <button class="jrp-btn primary" @click="openCreate">新建路由</button>
    </div>

    <div v-else-if="!groups.length" class="jrp-empty">
      <p class="jrp-empty-title">没有匹配的路由</p>
      <p class="jrp-empty-hint">换个关键词试试。</p>
    </div>

    <div v-else class="jrp-list">
      <section v-for="g in groups" :key="g.jumpId" class="jrp-group">
        <div class="jrp-group-head">
          <span class="jrp-group-name">{{ g.name }}</span>
          <span class="jrp-group-addr">{{ g.addr }}</span>
          <span class="jrp-group-count">{{ g.routes.length }} 条路由</span>
        </div>

        <div v-for="r in g.routes" :key="r.id" class="jrp-row">
          <span class="jrp-dot" :class="r.stopped ? 'off' : 'on'"></span>
          <span class="jrp-host" :class="{ miss: hostMissing(r.targetId) }" :title="hostAddr(r.targetId)">
            {{ hostName(r.targetId) }}
          </span>
          <span class="jrp-arrow">→</span>
          <span class="jrp-host" :class="{ miss: hostMissing(r.jumpId) }" :title="hostAddr(r.jumpId)">
            {{ hostName(r.jumpId) }}
          </span>
          <span class="jrp-state" :class="r.stopped ? 'off' : 'on'">
            {{ r.stopped ? '已停用' : '运行中' }}
          </span>
          <span v-if="r.viaShell" class="jrp-badge" title="跳板机只给 shell 时用中继模式">ViaShell</span>
          <span class="spacer"></span>
          <label class="st-switch" :title="r.stopped ? '启用该路由' : '停用该路由（新连接改走直连）'">
            <input type="checkbox" :checked="!r.stopped" @change="onToggle(r, $event)">
          </label>
          <button class="jrp-ico" title="编辑路由" @click="openEdit(r)">编辑</button>
          <button class="jrp-ico danger" title="删除路由" @click="remove(r)">删除</button>
        </div>
      </section>
    </div>

    <!-- 新增 / 编辑弹窗：挂到 body，避开工位容器 transform 造成的定位被困 -->
    <Teleport to="body">
      <div v-if="formOpen" class="mask show" @click.self="closeForm">
        <div class="modal jrp-modal" role="dialog" aria-modal="true">
          <div class="modal-head">
            <div class="modal-title">
              <h2>{{ form.id ? '编辑跳板路由' : '新建跳板路由' }}</h2>
              <p>目标主机经由跳板机连接</p>
            </div>
            <button class="modal-close" title="关闭 (Esc)" @click="closeForm">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
                <line x1="18" y1="6" x2="6" y2="18" />
                <line x1="6" y1="6" x2="18" y2="18" />
              </svg>
            </button>
          </div>

          <div class="jrp-form">
            <div v-for="key in PICKER_KEYS" :key="key" class="jrp-field">
              <label class="jrp-label">{{ key === 'target' ? '目标主机' : '跳板主机' }}</label>
              <div class="jrp-pick">
                <button class="jrp-pick-btn" @click="togglePicker(key)">
                  <template v-if="pickedHost(key)">
                    <span class="jrp-pick-name">{{ pickedName(key) }}</span>
                    <span class="jrp-pick-addr">{{ pickedAddr(key) }}</span>
                  </template>
                  <span v-else class="jrp-pick-ph">选择主机…</span>
                  <span class="jrp-caret">▾</span>
                </button>
                <div v-if="pickerOpen[key]" class="jrp-pop">
                  <input
                    :ref="el => setSearchEl(key, el)"
                    v-model="pickerQuery[key]"
                    class="jrp-input jrp-pop-search"
                    placeholder="搜索名称 / 地址 / 账号 / 分组"
                    autocomplete="off"
                    spellcheck="false"
                    @keydown="onPickerKey(key, $event)"
                  />
                  <div class="jrp-pop-list">
                    <button
                      v-for="(h, i) in pickerRows[key]"
                      :key="h.id"
                      class="jrp-pop-row"
                      :class="{ on: i === pickerCursor[key] }"
                      @mouseenter="pickerCursor[key] = i"
                      @click="selectHost(key, h)"
                    >
                      <span class="jrp-pop-name">{{ h.id }}</span>
                      <span class="jrp-pop-addr">{{ h.user }}@{{ h.ip }}:{{ h.port }}</span>
                    </button>
                    <div v-if="!pickerRows[key].length" class="jrp-pop-none">没有匹配的主机</div>
                  </div>
                </div>
              </div>
            </div>

            <div class="jrp-switch-row">
              <div class="jrp-sw-text">
                <span class="jrp-label">启用路由</span>
                <span class="jrp-hint">停用后配置保留，新连接改走直连</span>
              </div>
              <label class="st-switch" title="启用 / 停用该路由">
                <input type="checkbox" :checked="form.enabled" @change="onFormToggle('enabled', $event)">
              </label>
            </div>

            <div class="jrp-switch-row">
              <div class="jrp-sw-text">
                <span class="jrp-label">ViaShell 中继</span>
                <span class="jrp-hint">跳板机只提供 shell 时，用终端字节流中继</span>
              </div>
              <label class="st-switch" title="shell 中继模式">
                <input type="checkbox" :checked="form.viaShell" @change="onFormToggle('viaShell', $event)">
              </label>
            </div>

            <div class="jrp-field">
              <label class="jrp-label">中继前命令</label>
              <input
                v-model="form.relayPrelude"
                class="jrp-input"
                :disabled="!form.viaShell"
                placeholder="如 su - deploy（仅 ViaShell 生效）"
                autocomplete="off"
                spellcheck="false"
              />
            </div>

            <div class="jrp-field">
              <label class="jrp-label">中继程序</label>
              <input
                v-model="form.relayCommand"
                class="jrp-input"
                placeholder="nc %h %p"
                autocomplete="off"
                spellcheck="false"
              />
              <span class="jrp-hint">%h 为目标地址，%p 为目标端口</span>
            </div>
          </div>

          <div class="modal-foot">
            <span class="jrp-hint">同一台跳板机可挂多台目标，路由可多级串联</span>
            <span class="spacer"></span>
            <button class="jrp-btn" @click="closeForm">取消</button>
            <button class="jrp-btn primary" :disabled="saving" @click="save">保存</button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>

<style scoped>
.jrp-root {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  overflow: hidden;
  font-size: 12px;
  color: var(--text);
}

/* ---- 顶栏 ---- */
.jrp-bar {
  display: flex;
  align-items: center;
  gap: 8px;
  flex: none;
  padding: 8px 12px;
  border-bottom: 1px solid var(--border);
}
.spacer { flex: 1; }
.jrp-input {
  padding: 5px 9px;
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--panel-2);
  font: inherit;
  font-size: 11.5px;
  color: var(--text);
  min-width: 0;
}
.jrp-input:focus { outline: none; border-color: var(--border-strong); background: var(--input-focus-bg); }
.jrp-input:disabled { opacity: .45; cursor: not-allowed; }
.jrp-search { flex: 1; max-width: 320px; }
.jrp-count { font-size: 11px; color: var(--muted); white-space: nowrap; }
.jrp-btn {
  padding: 5px 12px;
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--panel-2);
  color: var(--text);
  font: inherit;
  font-size: 11.5px;
  cursor: pointer;
  white-space: nowrap;
}
.jrp-btn:hover:not(:disabled) { background: var(--hover); }
.jrp-btn:disabled { opacity: .5; cursor: default; }
.jrp-btn.primary {
  color: var(--green);
  border-color: color-mix(in srgb, var(--green) 40%, transparent);
  background: rgba(var(--accent-rgb), .1);
}
.jrp-btn.primary:hover:not(:disabled) { background: rgba(var(--accent-rgb), .18); }
.jrp-link {
  background: none;
  border: none;
  padding: 0;
  color: var(--green);
  cursor: pointer;
  font: inherit;
  font-size: 11.5px;
}
.jrp-error {
  display: flex;
  align-items: center;
  gap: 8px;
  flex: none;
  margin: 8px 12px 0;
  padding: 7px 10px;
  border: 1px solid color-mix(in srgb, var(--red) 40%, transparent);
  border-radius: 8px;
  color: var(--red);
  font-size: 11.5px;
}

/* ---- 列表 ---- */
.jrp-list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 8px 12px 12px;
}
.jrp-group { margin-bottom: 12px; }
.jrp-group-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  padding: 3px 4px 5px;
  border-bottom: 1px solid var(--border-soft);
}
.jrp-group-name {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.jrp-group-addr {
  font-family: var(--mono, monospace);
  font-size: 10.5px;
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.jrp-group-count { margin-left: auto; font-size: 10.5px; color: var(--muted); white-space: nowrap; }

.jrp-row {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 5px 6px;
  border-radius: 7px;
  min-width: 0;
}
.jrp-row:hover { background: var(--hover); }
.jrp-dot { flex: none; width: 8px; height: 8px; border-radius: 50%; }
.jrp-dot.on { background: var(--green); }
.jrp-dot.off { background: var(--muted-2); }
.jrp-host {
  flex: 0 1 auto;
  max-width: 190px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
  color: var(--text);
}
.jrp-host.miss { color: var(--red); }
.jrp-arrow { flex: none; color: var(--muted-2); font-size: 11px; }
.jrp-state {
  flex: none;
  padding: 1px 7px;
  border: 1px solid var(--border);
  border-radius: 999px;
  font-size: 10px;
  color: var(--muted);
  white-space: nowrap;
}
.jrp-state.on { color: var(--green); border-color: color-mix(in srgb, var(--green) 45%, transparent); }
.jrp-state.off { color: var(--muted); }
.jrp-badge {
  flex: none;
  padding: 1px 7px;
  border: 1px solid color-mix(in srgb, var(--cyan) 40%, transparent);
  border-radius: 999px;
  font-size: 10px;
  color: var(--cyan);
  white-space: nowrap;
}
.jrp-ico {
  flex: none;
  padding: 2px 8px;
  border: 1px solid transparent;
  border-radius: 6px;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 11px;
  cursor: pointer;
}
.jrp-ico:hover { background: var(--panel-2); color: var(--text); border-color: var(--border); }
.jrp-ico.danger:hover { color: var(--red); border-color: color-mix(in srgb, var(--red) 45%, transparent); }

/* ---- 空态 ---- */
.jrp-empty {
  flex: 1;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  padding: 20px;
  text-align: center;
}
.jrp-empty-title { margin: 0; font-size: 12.5px; color: var(--text); }
.jrp-empty-hint { margin: 0; max-width: 380px; font-size: 11.5px; color: var(--muted); }

/* ---- 弹窗表单 ---- */
.jrp-modal {
  width: 520px;
  height: auto;
  max-height: calc(100vh - 60px);
}
.jrp-form {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 14px 18px 16px;
}
.jrp-field { position: relative; margin-bottom: 12px; }
.jrp-label {
  display: block;
  margin-bottom: 4px;
  font-size: 11.5px;
  color: var(--muted);
}
.jrp-hint { font-size: 10.5px; color: var(--muted-2); }
.jrp-switch-row {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 7px 0;
}
.jrp-switch-row + .jrp-switch-row { border-top: 1px solid var(--border-soft); }
.jrp-sw-text { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
.jrp-sw-text .jrp-label { margin-bottom: 0; color: var(--text); }

/* ---- 主机下拉 ---- */
.jrp-pick { position: relative; }
.jrp-pick-btn {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  padding: 6px 9px;
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--panel-2);
  color: var(--text);
  font: inherit;
  font-size: 11.5px;
  text-align: left;
  cursor: pointer;
}
.jrp-pick-btn:hover { border-color: var(--border-strong); }
.jrp-pick-name { flex: none; color: var(--text-strong); font-weight: 600; }
.jrp-pick-addr {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--mono, monospace);
  font-size: 10.5px;
  color: var(--muted);
}
.jrp-pick-ph { flex: 1; color: var(--muted-2); }
.jrp-caret { flex: none; color: var(--muted-2); font-size: 10px; }
.jrp-pop {
  position: absolute;
  top: calc(100% + 4px);
  left: 0;
  right: 0;
  z-index: 20;
  padding: 6px;
  border: 1px solid var(--border-strong);
  border-radius: 9px;
  background: var(--panel);
  box-shadow: 0 12px 28px color-mix(in srgb, var(--shadow-color) 55%);
}
.jrp-pop-search { width: 100%; }
.jrp-pop-list { max-height: 190px; overflow-y: auto; margin-top: 6px; }
.jrp-pop-row {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  padding: 5px 8px;
  border: 0;
  border-radius: 6px;
  background: none;
  color: var(--text);
  font: inherit;
  font-size: 11.5px;
  text-align: left;
  cursor: pointer;
}
.jrp-pop-row.on { background: var(--hover); }
.jrp-pop-name {
  flex: none;
  max-width: 45%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-strong);
}
.jrp-pop-addr {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--mono, monospace);
  font-size: 10.5px;
  color: var(--muted);
}
.jrp-pop-none { padding: 14px 0; text-align: center; font-size: 11.5px; color: var(--muted); }
</style>
