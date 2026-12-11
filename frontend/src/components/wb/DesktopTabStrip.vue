<script setup lang="ts">
/**
 * 桌面工具条里的「标签页」条：在桌面视图里直接管标签。
 *
 * 标签栏（WbTabs）里就能切、能改名、能关；这里补的是一条同款标签条，
 * 让这些操作在桌面视图里就近可达，不用把视线挪到窗口顶部。
 *
 * 摆的位置同样有讲究：放在工具条与画面之间（画面矩形之外），原生视图
 * 盖不住、也点不到——浮在画面上的浮层会被原生视图盖住并吞掉鼠标事件。
 *
 * 为什么不用右键菜单：原生渲染视图是 webview 的兄弟视图、盖在 webview 之上，
 * 浮在画面矩形上的网页浮层会被画面盖住、点不到（原生层还会吞掉画面内的鼠标事件）。
 * 这条标签条摆在工具条与画面之间，落在画面矩形之外，永远可见可点；
 * 代价是画面区让出这一行高度（原生视图几何会随画面区尺寸变化自动更新）。
 */
import { nextTick, ref } from 'vue'
import { activeSessionId, closeSession, sessions, setSessionAlias } from '../../stores/session'
import type { Session } from '../../stores/session'

const emit = defineEmits<{ (e: 'close'): void }>()

/** 状态圆点：与标签栏同一套四态 */
function dotCls(state: string) {
  return state === 'online' ? 'st-ok'
    : state === 'connecting' ? 'st-info'
    : state === 'reconnecting' ? 'st-warn'
    : state === 'idle' ? 'st-idle'
    : 'st-err'
}

/** 协议角标：桌面标签与终端标签长得一样，得一眼分得出来 */
function protoLabel(s: Session): string {
  if (s.host.connType === 'rdp') return 'RDP'
  if (s.host.connType === 'vnc') return 'VNC'
  if (s.host.external === 'sftp') return 'SFTP'
  return 'SSH'
}

/* ---- 重命名（inline 编辑，与标签栏同一套交互） ---- */
const editingId = ref<string | null>(null)
const draft = ref('')
/**
 * 函数 ref 而非字符串 ref：v-for 内的字符串 ref 会被 Vue 收集成数组，
 * 拿到的就不是单个元素，focus()/select() 会失效。
 */
const renameInputEl = ref<HTMLInputElement | null>(null)
function setRenameInput(el: Element | { $el?: Element } | null) {
  renameInputEl.value = (el instanceof Element ? el : el?.$el ?? null) as HTMLInputElement | null
}

function startRename(s: Session) {
  editingId.value = s.id
  // 预填当前显示的名字（别名优先，空别名回落 host.id），而非仅 alias
  draft.value = s.alias || s.host.id
  void nextTick(() => {
    const el = renameInputEl.value
    if (!el) return
    el.focus()
    // select 放 rAF 里：nextTick 后浏览器可能仍在处理 mousedown/click 事件链，
    // 立即 select 会被重置光标位置（标签栏那边踩过这个坑）
    requestAnimationFrame(() => el.select())
  })
}

function commitRename() {
  const id = editingId.value
  if (id) {
    const el = renameInputEl.value
    const raw = el ? el.value : draft.value
    const trimmed = raw.trim()
    // 空输入不保存：名字保持原样
    if (trimmed) setSessionAlias(id, trimmed)
  }
  editingId.value = null
}

function cancelRename() {
  editingId.value = null
}

function onRenameKeydown(e: KeyboardEvent) {
  if (e.key === 'Enter') {
    e.preventDefault()
    ;(e.target as HTMLInputElement).blur()
  } else if (e.key === 'Escape') {
    e.preventDefault()
    cancelRename()
  }
}

/** 点标签：切过去。正在重命名时先不响应，避免改名被切标签打断 */
function pick(s: Session) {
  if (editingId.value) return
  activeSessionId.value = s.id
}
</script>

<template>
  <div class="dts-bar">
    <span class="dts-label">标签页</span>
    <div class="dts-scroll">
      <div
        v-for="s in sessions"
        :key="s.id"
        class="dts-tab"
        :class="{ active: s.id === activeSessionId }"
        @click="pick(s)"
      >
        <span class="dot" :class="dotCls(s.state)"></span>
        <input
          v-if="editingId === s.id"
          :ref="setRenameInput"
          v-model="draft"
          class="dts-rename"
          maxlength="50"
          autocapitalize="off"
          autocorrect="off"
          spellcheck="false"
          @click.stop
          @mousedown.stop
          @keydown="onRenameKeydown"
          @blur="commitRename"
        >
        <span v-else class="dts-name" title="双击重命名" @dblclick.stop="startRename(s)">
          {{ s.alias || s.host.id }}
        </span>
        <span class="dts-proto">{{ protoLabel(s) }}</span>
        <span class="dts-close" title="关闭标签" @click.stop="closeSession(s.id)">×</span>
      </div>
      <span v-if="!sessions.length" class="dts-empty">暂无标签页</span>
    </div>
    <span class="dts-hint">双击名称重命名</span>
    <button class="dts-fold" title="收起标签页" @click="emit('close')">×</button>
  </div>
</template>

<style scoped>
.dts-bar {
  /* 摆在工具条与画面之间：占用一行高度，画面区让出来（原生视图几何跟着变） */
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 8px;
  height: 30px;
  padding: 0 8px;
  background: rgba(20, 24, 32, 0.82);
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
  font-size: 12px;
  color: #d8dee9;
}

.dts-label {
  flex-shrink: 0;
  font-size: 11px;
  color: #9aa4b2;
}

.dts-scroll {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  align-items: center;
  gap: 6px;
  overflow-x: auto;
  overflow-y: hidden;
}

.dts-scroll::-webkit-scrollbar {
  height: 0;
  width: 0;
}

.dts-tab {
  flex: 0 0 auto;
  max-width: 220px;
  display: flex;
  align-items: center;
  gap: 6px;
  height: 22px;
  padding: 0 8px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.06);
  color: inherit;
  cursor: pointer;
  white-space: nowrap;
}

.dts-tab:hover {
  background: rgba(255, 255, 255, 0.14);
}

.dts-tab.active {
  color: #7ee2ac;
  border-color: #2f9e6e;
  background: rgba(255, 255, 255, 0.1);
}

.dts-name {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}

.dts-proto {
  flex-shrink: 0;
  font-size: 10px;
  color: #9aa4b2;
}

.dts-rename {
  flex: 1 1 auto;
  min-width: 0;
  width: 110px;
  box-sizing: border-box;
  background: transparent;
  border: 1px solid #2f9e6e;
  border-radius: 3px;
  outline: none;
  color: #d8dee9;
  font-size: 11.5px;
  font-family: inherit;
  padding: 1px 4px;
  user-select: text;
}

.dts-close {
  width: 15px;
  height: 15px;
  flex-shrink: 0;
  display: grid;
  place-items: center;
  font-size: 13px;
  line-height: 1;
  color: rgba(255, 255, 255, 0.35);
  border-radius: 4px;
  transition: color 0.15s;
}

.dts-tab:hover .dts-close {
  color: #9aa4b2;
}

.dts-close:hover {
  background: rgba(255, 255, 255, 0.16);
  color: #ff9d9a;
}

.dts-empty {
  font-size: 11px;
  color: #9aa4b2;
}

.dts-hint {
  flex-shrink: 0;
  font-size: 11px;
  color: #9aa4b2;
}

.dts-fold {
  flex-shrink: 0;
  width: 20px;
  height: 20px;
  display: grid;
  place-items: center;
  border: none;
  border-radius: 5px;
  background: transparent;
  color: #9aa4b2;
  font-size: 13px;
  line-height: 1;
  cursor: pointer;
}

.dts-fold:hover {
  background: rgba(255, 255, 255, 0.14);
  color: #d8dee9;
}
</style>
