<script setup lang="ts">
import { computed, ref } from 'vue'
import { hosts, sortByRecency } from '../../stores/hosts'
import { activeSession, openSession } from '../../stores/session'

const q = ref('')

const groups = computed(() => {
  const kw = q.value.trim().toLowerCase()
  const map = new Map<string, typeof hosts.value>()
  hosts.value.forEach(h => {
    if (kw && !(h.id.toLowerCase().includes(kw) || h.ip.includes(kw) || h.user.toLowerCase().includes(kw) || h.group.toLowerCase().includes(kw))) {
      return
    }
    const list = map.get(h.group) ?? []
    list.push(h)
    map.set(h.group, list)
  })
  // 组内主机按最后保存时间倒序（最近改动的排最前），与首页主机列表同一口径；
  // 分组本身的先后不动，避免每次打开右栏分组都在跳
  return [...map.entries()].map(([name, list]) => ({ name, list: sortByRecency(list) }))
})
</script>

<template>
  <div class="hosts-root">
    <div class="search">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
           stroke-linecap="round"><circle cx="11" cy="11" r="7"></circle>
        <line x1="21" y1="21" x2="16.7" y2="16.7"></line></svg>
      <input v-model="q" type="text" placeholder="筛选主机…" autocomplete="off">
    </div>

    <div class="host-list">
      <div v-if="!groups.length" class="hosts-empty">没有匹配的主机</div>
      <template v-for="g in groups" :key="g.name">
        <div class="group-label">{{ g.name }}</div>
        <div
          v-for="h in g.list"
          :key="h.id"
          class="host"
          :class="{ active: activeSession?.host.id === h.id }"
          @click="openSession(h.id)"
        >
          <div class="host-info">
            <div class="host-name">{{ h.id }}</div>
            <div class="host-meta">{{ h.user }}@{{ h.ip }}:{{ h.port }}</div>
          </div>
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped>
/* 右栏「主机」页签内容：宽度/背景/边框由 RightPanel 提供，这里只管纵向填充 */
.hosts-root {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
.hosts-empty {
  padding: 14px 8px;
  font-size: 11.5px;
  color: var(--muted-2);
  text-align: center;
}
</style>
