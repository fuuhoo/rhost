/**
 * SFTP 写操作的 sudo 提权包装。
 *
 * 背景：SFTP 子系统以 SSH 登录用户身份运行，协议本身没有 sudo；对 `/etc/docker`、
 * `/etc/nginx` 等 root 目录做新建/修改时，后端会把权限不足的 SFTP 写操作回退到
 * SSH exec 执行 `sudo`（先自动试免密 `sudo -n`，不行则返回哨兵 `SUDO_PASSWORD_REQUIRED`）。
 * 本模块在捕获该哨兵后：先用本会话内存中缓存的 sudo 密码重试，再不行弹密码框询问，
 * 成功后写入内存缓存（复用工具箱 toolboxSudo，绝不落盘、不进日志）。
 */
import { invoke } from '@tauri-apps/api/core'
import { promptPassword } from '../composables/usePasswordPrompt'
import { cachedSudo, forgetSudo, rememberSudo } from './toolboxSudo'
import { errText } from './errText'

export const SUDO_REQUIRED = 'SUDO_PASSWORD_REQUIRED'
export const SUDO_INCORRECT = 'SUDO_PASSWORD_INCORRECT'

/** 后端已加 `sudoPassword` 可选参数的 SFTP 命令（其余命令调用时不多带参数） */
const SUDO_CAPABLE = new Set([
  'sftp_mkdir',
  'sftp_mkdir_all',
  'sftp_create_file',
  'sftp_remove',
  'sftp_rename',
  'sftp_set_perm',
  'sftp_upload',
])

export function isSudoRequired(e: unknown): boolean {
  const m = errText(e)
  return m.includes(SUDO_REQUIRED) || m.includes(SUDO_INCORRECT) || isPermissionText(m)
}

/** 原始权限拒绝文本兜底：个别 SFTP 服务端报错文案非标准、后端未映射成哨兵时也能触发提权 */
export function isPermissionText(e: unknown): boolean {
  const s = errText(e).toLowerCase()
  return s.includes('permission denied') || s.includes('permissiondenied') || s.includes('eacces')
}

/** 后端返回的权限类英文串 → 中文友好说明（保留原始细节） */
function friendlyErr(raw: string): string {
  const lower = raw.toLowerCase()
  if (lower.includes('permission denied') || lower.includes('permissiondenied') || lower.includes('eacces')) {
    return `权限不足（当前 SSH 用户无写权限，且未使用或未通过 sudo）：${raw}`
  }
  return raw
}

/**
 * 先普通执行 `fn(undefined)`，遇到 sudo 哨兵再带密码重试。
 * - 非 sudo 类错误原样抛出（不包装、不改字符串），让上传冲突/跳过/自动重试等
 *   既有 catch 分支照旧工作；
 * - 密码只在内存缓存中流转，取消或密码错误均明确报错，绝不静默当成成功。
 */
export async function withSudoRetry<T>(
  sessionId: string,
  targetDesc: string,
  actionLabel: string,
  fn: (sudoPassword?: string) => Promise<T>,
): Promise<T> {
  // 1. 先普通执行：普通权限能写的路径绝不走 sudo（避免在用户家目录建出 root 属主文件），
  //    后端遇到权限不足时已自动试过免密 sudo，免密可行则这里直接就成功了。
  try {
    return await fn(undefined)
  } catch (e) {
    if (!isSudoRequired(e)) throw e
  }

  // 2. 需要密码：先试内存缓存（缓存密码失效则清掉再问），再弹密码框
  const cached = cachedSudo(sessionId)
  if (cached) {
    try {
      return await fn(cached)
    } catch (e) {
      if (!isSudoRequired(e)) throw e
      forgetSudo(sessionId)
    }
  }

  const pw = await promptPassword(
    `${actionLabel}「${targetDesc}」需要 root 权限：当前登录用户对该路径没有写权限（或目标归 root 所有）。请输入该主机的 sudo 密码；密码仅保存在内存中，断开连接即清除。`,
    '需要 sudo 权限',
    '输入 sudo 密码',
  )
  if (pw === null) {
    throw new Error('已取消输入 sudo 密码（操作未执行）')
  }
  if (!pw) {
    throw new Error('sudo 密码为空，操作未执行')
  }
  try {
    const out = await fn(pw)
    rememberSudo(sessionId, pw)
    return out
  } catch (e) {
    if (errText(e).includes(SUDO_INCORRECT)) {
      forgetSudo(sessionId)
      throw new Error('sudo 密码错误，操作未执行（请重试并核对密码）')
    }
    if (isSudoRequired(e)) {
      throw new Error('sudo 提权未通过（操作未执行）')
    }
    throw e
  }
}

/**
 * 调用支持 sudo 回退的 SFTP 写命令（mkdir / create_file / rename / remove / set_perm）。
 * 与 `invoke` 的区别：始终 reject `Error` 实例，且消息保证非空可读。
 */
export async function invokeSftpWrite<T = void>(
  cmd: string,
  args: Record<string, unknown>,
  sessionId: string,
  actionLabel: string,
  targetDesc: string,
): Promise<T> {
  const capable = SUDO_CAPABLE.has(cmd)
  const call = (sudoPassword?: string) =>
    invoke<T>(cmd, sudoPassword !== undefined && capable ? { ...args, sessionId, sudoPassword } : { ...args, sessionId })

  try {
    if (!capable) return await call()
    return await withSudoRetry(sessionId, targetDesc, actionLabel, call)
  } catch (e) {
    throw new Error(friendlyErr(errText(e)))
  }
}
