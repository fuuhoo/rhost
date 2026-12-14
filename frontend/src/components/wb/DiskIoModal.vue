<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue'
import { toast } from '../../composables/useToast'
import {
  activeHost, activeMetrics, activeSession, metricsIoFull,
  type IoServiceData,
} from '../../stores/session'
import { copyText } from '../../stores/keys'

/**
 * 磁盘 IO 弹窗：全部服务的读写速率表，点表头按 服务 / 读 / 写 / 合计 排序。
 *
 * 与侧栏小表的区别：
 * - 数据源是全量 `io.all`（打开弹窗期间向后端订阅 metrics_io_full），
 *   不受侧栏 12 条榜单截断限制；
 * - 速率用**显式单位**（B/s、KB/s、MB/s、GB/s）而不是侧栏的紧凑写法，
 *   弹窗空间宽，单位写全更易读。
 */
const props = defineProps<{ visible: boolean }>()
const emit = defineEmits<{ (e: 'update:visible', v: boolean): void }>()

type SortKey = 'name' | 'read' | 'write' | 'total'
const sortKey = ref<SortKey>('total')
/** 数值列默认降序，文本列默认升序；再点同一列表头翻转 */
const sortDir = ref<-1 | 1>(-1)

const COLS: { key: SortKey; label: string; numeric: boolean }[] = [
  { key: 'name', label: '服务', numeric: false },
  { key: 'read', label: '读取速率', numeric: true },
  { key: 'write', label: '写入速率', numeric: true },
  { key: 'total', label: '合计', numeric: true },
]

const io = computed(() => activeMetrics.value?.io ?? null)
/** 全量未到达前先用侧栏榜单垫底，避免打开后 2s 空窗 */
const fullArrived = computed(() => io.value?.all !== undefined)
const rows = computed<IoServiceData[]>(() => io.value?.all ?? io.value?.services ?? [])

const sorted = computed(() => {
  const key = sortKey.value
  const dir = sortDir.value
  return [...rows.value].sort((a, b) => {
    let c = 0
    if (key === 'read') c = a.read - b.read
    else if (key === 'write') c = a.write - b.write
    else if (key === 'total') c = (a.read + a.write) - (b.read + b.write)
    else c = a.name.localeCompare(b.name)
    return c * dir
  })
})

function toggleSort(key: SortKey) {
  if (sortKey.value === key) {
    sortDir.value = sortDir.value === -1 ? 1 : -1
  } else {
    sortKey.value = key
    sortDir.value = key === 'name' ? 1 : -1
  }
}
function arrow(key: SortKey) {
  return sortKey.value === key ? (sortDir.value === -1 ? '↓' : '↑') : ''
}

/** 显式单位的速率文本：字节每秒，1024 进制 */
function fmtRate(bps: number) {
  if (!bps || bps < 1) return '0 B/s'
  if (bps >= 1024 ** 3) return `${(bps / 1024 ** 3).toFixed(2)} GB/s`
  if (bps >= 1024 ** 2) return `${(bps / 1024 ** 2).toFixed(2)} MB/s`
  if (bps >= 1024) return `${(bps / 1024).toFixed(2)} KB/s`
  return `${Math.round(bps)} B/s`
}

async function copyName(text: string) {
  const ok = await copyText(text)
  toast(ok ? `${text} 已复制` : '复制失败', ok ? 'ok' : 'err', 1200)
}

/** 订阅随弹窗开合；会话切换时先退订旧会话再订新的，避免旧会话一直推全量 */
function subscribe(on: boolean, id = activeSession.value?.backendId) {
  if (id) metricsIoFull(id, on)
}
watch(() => props.visible, v => subscribe(v))
watch(() => activeSession.value?.backendId, (id, old) => {
  if (!props.visible) return
  if (old && old !== id) metricsIoFull(old, false)
  subscribe(true, id)
})
onUnmounted(() => subscribe(false))

function close() {
  emit('update:visible', false)
}
function onKey(e: KeyboardEvent) {
  if (props.visible && e.key === 'Escape') {
    e.preventDefault()
    close()
  }
}
document.addEventListener('keydown', onKey)
onUnmounted(() => document.removeEventListener('keydown', onKey))
</script>

<template>
  <!-- 弹窗挂到 body：左栏祖先一旦有 transform/contain，fixed 遮罩会被困在栏内 -->
  <Teleport to="body">
  <div class="mask" :class="{ show: visible }" @click.self="close">
    <div class="modal dio-modal" role="dialog" aria-modal="true" aria-labelledby="dioTitle">
      <div class="modal-head">
        <div class="modal-title">
          <h2 id="dioTitle">磁盘 IO</h2>
          <p>
            {{ activeHost?.label || activeHost?.ip || '当前会话' }} ·
            整机读 {{ fmtRate(io?.read_rate ?? 0) }} · 写 {{ fmtRate(io?.write_rate ?? 0) }}
            <span
              v-if="io?.services_source === 'proc'" class="dio-src"
              title="该主机的 cgroup v1 未启用 blkio 控制器，改用进程级统计：只能看到当前登录用户可读的进程"
            >（进程级统计，仅含当前用户可见的进程）</span>
          </p>
        </div>
        <button class="modal-close" title="关闭 (Esc)" @click="close">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
            <line x1="18" y1="6" x2="6" y2="18" />
            <line x1="6" y1="6" x2="18" y2="18" />
          </svg>
        </button>
      </div>

      <div class="dio-head">
        <button
          v-for="c in COLS" :key="c.key" class="dio-th" :class="{ num: c.numeric, on: sortKey === c.key }"
          :title="`按${c.label}排序`" @click="toggleSort(c.key)"
        >
          {{ c.label }}<i class="dio-arrow">{{ arrow(c.key) }}</i>
        </button>
      </div>

      <div class="dio-body">
        <div v-if="!rows.length" class="dio-empty">
          {{ io?.services_supported === false ? (io.unsupported_reason || '该主机不支持按服务统计') : '等待采集…' }}
        </div>
        <div v-for="s in sorted" :key="s.kind + s.name" class="dio-row">
          <span class="dio-name">
            <i class="kind" :class="s.kind">{{ s.kind === 'ctr' ? '容器' : '服务' }}</i>
            <button
              type="button" class="sn" :title="`点击复制名称：${s.name}`"
              @click.stop="copyName(s.name)"
            >{{ s.name }}</button>
          </span>
          <span class="dio-num r">{{ fmtRate(s.read) }}</span>
          <span class="dio-num w">{{ fmtRate(s.write) }}</span>
          <span class="dio-num t">{{ fmtRate(s.read + s.write) }}</span>
        </div>
      </div>

      <div class="dio-foot">
        <span v-if="!fullArrived" class="dio-loading">全量服务加载中，当前先显示榜单 {{ rows.length }} 条…</span>
        <span v-else>显示 {{ sorted.length }} 个服务</span>
        <span class="dio-tip">点表头切换排序；再次点击反向；点击服务名可复制</span>
      </div>
    </div>
  </div>
  </Teleport>
</template>

<style scoped>
.dio-modal {
  width: 720px;
  height: min(640px, calc(100vh - 80px));
  display: flex;
  flex-direction: column;
}
.dio-head,
.dio-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) 120px 120px 120px;
  align-items: center;
  gap: 10px;
  padding: 0 18px;
}
.dio-head {
  flex-shrink: 0;
  border-bottom: 1px solid var(--border);
  background: var(--panel-2);
}
.dio-th {
  display: flex;
  align-items: center;
  gap: 4px;
  padding: 8px 0;
  border: 0;
  background: none;
  font: inherit;
  font-size: 11.5px;
  font-weight: 600;
  color: var(--muted);
  cursor: pointer;
  text-align: left;
  white-space: nowrap;
}
.dio-th.num { justify-content: flex-end; }
.dio-th:hover { color: var(--text); }
.dio-th.on { color: var(--green); }
.dio-arrow { font-style: normal; width: 10px; }
/* 进程级兜底的口径说明 */
.dio-src {
  margin-left: 6px;
  font-size: 10.5px;
  color: var(--muted-2);
}
.dio-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 4px 0;
}
.dio-row {
  padding-top: 5px;
  padding-bottom: 5px;
  font-size: 12px;
  /* 百行表只渲染视口内的行，滚动不卡 */
  content-visibility: auto;
  contain-intrinsic-size: auto 26px;
}
.dio-row:nth-child(even) { background: rgba(128, 128, 128, .06); }
.dio-row:hover { background: var(--panel-2); }
.dio-name {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}
/* 服务/容器徽标：与侧栏同款 */
.dio-name .kind {
  flex: 0 0 auto;
  padding: 0 5px;
  border-radius: 8px;
  font-style: normal;
  font-size: 9.5px;
  line-height: 15px;
  background: rgba(94, 156, 214, 0.16);
  color: #5b9bd5;
}
.dio-name .kind.ctr {
  background: rgba(126, 200, 130, 0.18);
  color: #6cbf75;
}
html[data-theme="light"] .dio-name .kind {
  background: #eaf3fb;
  color: #3e7fc0;
}
html[data-theme="light"] .dio-name .kind.ctr {
  background: #e8f6ea;
  color: #3f8f4a;
}
.dio-name .sn {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  padding: 0;
  border: 0;
  background: none;
  font: inherit;
  color: var(--text);
  text-align: left;
  cursor: copy;
}
.dio-name .sn:hover { text-decoration: underline dotted; }
.dio-name .sn:focus-visible {
  outline: 1px solid var(--blue);
  outline-offset: 1px;
}
.dio-num {
  text-align: right;
  font-family: var(--mono, monospace);
  font-size: 11.5px;
  color: var(--muted);
}
.dio-num.t { color: var(--text); }
.dio-empty {
  padding: 30px 0;
  text-align: center;
  font-size: 12px;
  color: var(--muted-2);
}
.dio-foot {
  flex-shrink: 0;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 9px 18px;
  border-top: 1px solid var(--border);
  font-size: 11px;
  color: var(--muted-2);
}
.dio-loading { color: var(--amber, #d19a06); }
</style>
