<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { open, save } from '@tauri-apps/plugin-dialog'
import { toast } from '../composables/useToast'
import { filter, groupFilter, showNewConn, viewStyle } from '../stores/hosts'
import { groupExpanded, groupedView } from '../stores/hostDisplay'
import { allGroups, groupStats } from '../stores/groups'
import {
  exportConfig,
  importHosts,
  isEncryptedConfig,
  readImportFile,
  reloadAllAfterImport,
} from '../stores/appConfig'
import { promptPassword } from '../composables/usePasswordPrompt'
import { isTauri } from '../lib/tauri'
import type { ViewStyle } from '../types'

const VIEWS: { style: ViewStyle; title: string }[] = [
  { style: 'list', title: '列表视图' },
  { style: 'card', title: '卡片视图' },
  { style: 'grid', title: '网格视图' },
  { style: 'compact', title: '紧凑视图' },
]

const VIEW_SVGS: Record<ViewStyle, string> = {
  list: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><line x1="3" y1="6" x2="3.01" y2="6"/><line x1="3" y1="12" x2="3.01" y2="12"/><line x1="3" y1="18" x2="3.01" y2="18"/></svg>',
  card: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg>',
  grid: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="18" height="7" rx="1.5"/><rect x="3" y="14" width="18" height="7" rx="1.5"/></svg>',
  compact: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="3" y1="6" x2="21" y2="6"/><line x1="3" y1="10" x2="21" y2="10"/><line x1="3" y1="14" x2="21" y2="14"/><line x1="3" y1="18" x2="21" y2="18"/></svg>',
}

// 分组被重命名/删除后，筛选值可能已不在候选里——回落到全部分组
watch(
  () => allGroups.value.map(g => g.name).join('\n'),
  names => {
    if (groupFilter.value && !names.split('\n').includes(groupFilter.value)) {
      groupFilter.value = ''
    }
  },
)

function onSwitch(style: ViewStyle) {
  viewStyle.value = style
  toast(
    `已切换到${{ list: '列表视图', card: '卡片视图', grid: '网格视图', compact: '紧凑视图' }[style]}`,
    'info',
    1400,
  )
}

/* ---- 分组视图：一键展开 / 收起全部分组 ---- */
const expandableGroups = computed(() => groupStats.value.filter(s => s.total > 0))
const allExpanded = computed(
  () =>
    expandableGroups.value.length > 0 &&
    expandableGroups.value.every(s => !!groupExpanded.value[s.def.name]),
)

function toggleAllGroups() {
  const expanding = !allExpanded.value
  const next: Record<string, boolean> = {}
  if (expanding) {
    for (const s of expandableGroups.value) next[s.def.name] = true
  }
  groupExpanded.value = next
  toast(expanding ? '已展开全部分组' : '已收起全部分组', 'info', 1400)
}

/** 从 JSON 配置文件导入主机（仅合并主机+分组，不动本地设置/密钥/界面状态） */
const importing = ref(false)
async function onImportHosts() {
  if (!isTauri) {
    toast('请在桌面端使用「导入主机」', 'info', 2000)
    return
  }
  const selected = await open({
    multiple: false,
    title: '选择要导入的配置文件',
    filters: [{ name: 'JSON 配置文件', extensions: ['json'] }],
  })
  if (!selected || typeof selected !== 'string') return
  importing.value = true
  try {
    const file = await readImportFile(selected)
    let password: string | undefined
    if (isEncryptedConfig(file.text)) {
      const pw = await promptPassword(
        '请输入导出时设置的密码',
        '导入配置',
        '输入密码',
      )
      if (pw === null) return
      password = pw
    }
    const s = await importHosts(file.text, file.fileName, password)
    await reloadAllAfterImport()
    toast(
      `导入完成：新增主机 ${s.connectionsAdded} 台，重名改名 ${s.connectionsRenamed} 台，新增分组 ${s.groupsAdded} 个`,
      'ok',
      4000,
    )
  } catch (e) {
    toast(`导入失败：${String(e)}`, 'err', 5000)
  } finally {
    importing.value = false
  }
}

/** 导出全部主机与分组（scope=hosts，强制密码加密，与设置页导出同一链路） */
const exporting = ref(false)
const EXPORT_PW_MIN = 6

function timeStamp() {
  const d = new Date()
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}_${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`
}

async function askExportPassword(): Promise<string | null> {
  const pw = await promptPassword(
    '该密码仅用于此文件加密，丢失后无法恢复',
    '导出主机',
    `设置加密密码（至少 ${EXPORT_PW_MIN} 位）`,
  )
  if (pw === null) return null
  if (pw.length < EXPORT_PW_MIN) {
    toast(`密码至少 ${EXPORT_PW_MIN} 位`, 'err', 2600)
    return null
  }
  const again = await promptPassword('请再次输入密码', '确认密码', '再次输入密码')
  if (again === null) return null
  if (pw !== again) {
    toast('两次输入的密码不一致', 'err', 2600)
    return null
  }
  return pw
}

async function onExportHosts() {
  if (!isTauri) {
    toast('请在桌面端使用「导出主机」', 'info', 2000)
    return
  }
  const password = await askExportPassword()
  if (password === null) return
  const path = await save({
    title: '导出主机',
    defaultPath: `rhost_hosts_${timeStamp()}.json`,
    filters: [{ name: 'JSON 配置文件', extensions: ['json'] }],
  })
  if (!path) return
  exporting.value = true
  try {
    const abs = await exportConfig(path, 'hosts', false, false, password)
    toast(`主机已导出：${abs}`, 'ok', 3200)
  } catch (e) {
    toast(`导出失败：${String(e)}`, 'err', 4000)
  } finally {
    exporting.value = false
  }
}
</script>

<template>
  <div>
    <div class="toolbar">
      <div class="search-box">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round"><circle cx="11" cy="11" r="7"></circle>
          <line x1="21" y1="21" x2="16.7" y2="16.7"></line></svg>
        <input
          v-model="filter"
          type="text"
          :placeholder="groupedView ? '搜索分组或主机…' : '搜索主机、IP 或用户…'"
          autocomplete="off"
        >
      </div>

      <button
        type="button"
        class="btn"
        :class="{ on: groupedView }"
        :title="groupedView ? '切换为平铺显示' : '按分组显示'"
        :aria-pressed="groupedView"
        @click="groupedView = !groupedView"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
        </svg>
        <span>分组</span>
      </button>

      <button
        v-if="groupedView"
        type="button"
        class="btn"
        :title="allExpanded ? '收起全部分组' : '展开全部分组'"
        @click="toggleAllGroups"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
             stroke-linecap="round" stroke-linejoin="round">
          <template v-if="allExpanded">
            <polyline points="17 11 12 6 7 11" />
            <polyline points="17 18 12 13 7 18" />
          </template>
          <template v-else>
            <polyline points="7 13 12 18 17 13" />
            <polyline points="7 6 12 11 17 6" />
          </template>
        </svg>
        <span>{{ allExpanded ? '收起全部' : '展开全部' }}</span>
      </button>

      <select
        v-if="!groupedView"
        v-model="groupFilter"
        class="filter-select"
        :class="{ active: !!groupFilter }"
        title="按分组筛选"
      >
        <option value="">全部分组</option>
        <option v-for="g in allGroups" :key="g.name" :value="g.name">{{ g.name }}</option>
      </select>

      <div v-if="!groupedView" class="view-switch">
        <button
          v-for="v in VIEWS"
          :key="v.style"
          class="vs-btn"
          :class="{ active: viewStyle === v.style }"
          :title="v.title"
          @click="onSwitch(v.style)"
        >
          <span v-html="VIEW_SVGS[v.style]"></span>
        </button>
      </div>

      <div class="toolbar-actions">
        <button class="btn primary" @click="showNewConn = true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.3"
               stroke-linecap="round"><line x1="12" y1="5" x2="12" y2="19"></line>
            <line x1="5" y1="12" x2="19" y2="12"></line></svg>
          <span>新建连接</span>
        </button>
        <button class="btn" :disabled="importing || exporting" @click="onImportHosts">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
               stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path>
            <polyline points="7 10 12 15 17 10"></polyline>
            <line x1="12" y1="15" x2="12" y2="3"></line>
          </svg>
          <span>{{ importing ? '导入中…' : '导入主机' }}</span>
        </button>
        <button class="btn" :disabled="exporting || importing" @click="onExportHosts">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
               stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path>
            <polyline points="17 8 12 3 7 8"></polyline>
            <line x1="12" y1="3" x2="12" y2="15"></line>
          </svg>
          <span>{{ exporting ? '导出中…' : '导出主机' }}</span>
        </button>
      </div>
    </div>
  </div>
</template>
