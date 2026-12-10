<script setup lang="ts">
import { connTypeFilter } from '../stores/hosts'

/** 连接类型筛选页签；空串是「全部」 */
const TABS: { value: '' | 'ssh' | 'vnc' | 'rdp'; label: string }[] = [
  { value: '', label: '全部' },
  { value: 'ssh', label: 'SSH' },
  { value: 'vnc', label: 'VNC' },
  { value: 'rdp', label: 'RDP' },
]
</script>

<template>
  <div class="type-tabs" role="tablist" aria-label="按连接类型筛选">
    <button
      v-for="t in TABS"
      :key="t.value || 'all'"
      type="button"
      class="tt-btn"
      :class="{ active: connTypeFilter === t.value }"
      role="tab"
      :aria-selected="connTypeFilter === t.value"
      @click="connTypeFilter = t.value"
    >
      {{ t.label }}
    </button>
  </div>
</template>
