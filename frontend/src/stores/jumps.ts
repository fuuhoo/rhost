import { invoke } from '@tauri-apps/api/core'
import { ref } from 'vue'

/**
 * 跳板路由：一条路由表示「目标主机经由哪台跳板机连接」。
 *
 * 路由表由后端持久化（jump_routes.json），前端只做展示与编辑；
 * 链的解析（成环、断链）也在后端做，前端不重复这套判断。
 */
export interface JumpRoute {
  id: string
  /** 目标主机 id */
  targetId: string
  /** 跳板主机 id */
  jumpId: string
  /** 停用：路由仍在表里，新连接改走直连 */
  stopped: boolean
  /** shell 中继：跳板机只给 shell（要先切账号）时用终端字节流中继 */
  viaShell: boolean
  /** 中继前在跳板机上敲入的命令（如切换账号），一行 */
  relayPrelude: string
  /** 中继程序：把标准输入输出接到下一跳，默认 `nc %h %p` */
  relayCommand: string
}

/** 后端解析出的跳板链上的一跳（按连接顺序：最外层在前） */
export interface JumpChainHop {
  /** 跳板主机 id（前端据此去钥匙串取该跳的密码） */
  hostId: string
  host: string
  port: number
  username: string
  /** 跳板机的私钥路径（公钥认证时用） */
  keyPath: string | null
  viaShell: boolean
  relayPrelude: string
  relayCommand: string
}

/** 全部路由 */
export const jumpRoutes = ref<JumpRoute[]>([])

/** 读取全部路由 */
export async function loadJumpRoutes(): Promise<void> {
  jumpRoutes.value = await invoke<JumpRoute[]>('load_jump_routes')
}

/** 新增或更新一条路由（按 id 覆盖） */
export async function saveJumpRoute(route: JumpRoute): Promise<void> {
  await invoke('save_jump_route', { route })
  await loadJumpRoutes()
}

/** 删除一条路由 */
export async function deleteJumpRoute(id: string): Promise<void> {
  await invoke('delete_jump_route', { id })
  await loadJumpRoutes()
}

/**
 * 解析目标主机的跳板链（按连接顺序：最外层在前）。空数组 = 直连目标。
 * 断链（成环、跳板主机已删）时后端返回 `JUMP_CHAIN_INVALID:` 前缀错误。
 */
export async function resolveJumpChain(targetId: string): Promise<JumpChainHop[]> {
  return await invoke<JumpChainHop[]>('resolve_jump_chain', { targetId })
}
