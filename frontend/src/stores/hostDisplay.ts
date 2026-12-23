import { ref, watch } from 'vue'
import { isTauri } from '../lib/tauri'
import { onConfigLoad, patchUiState } from './appConfig'

/** 主机页是否按分组显示；false = 平铺列表（原「主机」页），true = 分组视角（原「分组」页） */
export const groupedView = ref(false)

/** 分组视图下各分组的展开状态（key 为分组名）；列表与工具栏「展开/收起全部」共用 */
export const groupExpanded = ref<Record<string, boolean>>({})

/** hydrate 当次赋值不回写 */
let hydrated = false

onConfigLoad(snap => {
  hydrated = false
  groupedView.value = snap.uiState.groupedView === true
  hydrated = true
})

watch(
  groupedView,
  v => {
    if (!isTauri || !hydrated) return
    patchUiState({ groupedView: v })
  },
  { flush: 'sync' },
)
