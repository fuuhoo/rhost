<script setup lang="ts">
import { computed } from 'vue'
import MonitorPanel from '../components/wb/MonitorPanel.vue'
import WbTabs from '../components/wb/WbTabs.vue'
import TerminalPane from '../components/wb/TerminalPane.vue'
import DesktopPane from '../components/wb/DesktopPane.vue'
import DockPanel from '../components/wb/DockPanel.vue'
import QuickConnectModal from '../components/wb/QuickConnectModal.vue'
import { activeSession, desktopWindowFullscreen, dockVisible, isDesktopSession, monitorVisible, sftpFillActive } from '../stores/session'

/** 活动会话是远程桌面（VNC / RDP）时切换到画布渲染器 */
const activeIsDesktop = computed(() => {
  const s = activeSession.value
  return !!s && isDesktopSession(s)
})
</script>

<template>
  <div class="workbench-root">
    <div class="body">
      <!-- 远程桌面会话没有 SSH 通道，监控面板（主机指标）不适用 -->
      <MonitorPanel v-show="monitorVisible && !activeIsDesktop" />

      <main class="workspace" :class="{ 'sftp-fill': sftpFillActive }">
        <!-- 标签栏常驻：远程桌面会话与终端会话同处这条栏，多标签随时切；
             整个窗口全屏时隐藏（画面占满整屏，退路用 F11 与悬浮工具条） -->
        <WbTabs v-show="!desktopWindowFullscreen" />

        <!-- sftp:// 外部连接无 PTY：终端让位，由底部面板（SFTP）占满工作区 -->
        <TerminalPane v-show="!sftpFillActive && !activeIsDesktop" />

        <!-- 远程桌面（VNC / RDP）：画布渲染器，与终端互斥 -->
        <DesktopPane v-show="!sftpFillActive && activeIsDesktop" />

        <!-- 远程桌面会话不需要底部的文件管理面板：整块屏幕留给画面 -->
        <DockPanel v-show="(dockVisible || sftpFillActive) && !activeIsDesktop" />
      </main>
    </div>

    <!-- 标签栏「+」的落点：自身 Teleport 到 body，故可与工作台同生命周期常驻 -->
    <QuickConnectModal />
  </div>
</template>
