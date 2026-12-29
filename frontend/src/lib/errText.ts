/**
 * 把任意抛出的值转成可读错误文本。
 *
 * Tauri `invoke` 失败 reject 的通常是后端 `Result<_, String>` 里的**字符串**，
 * 而不是 `Error` 实例；对字符串取 `.message` 会得到 `undefined`（曾在 SFTP 新建
 * 文件夹时报「新建文件夹失败：undefined」）。所有 catch 分支取文案统一走这里。
 */
export function errText(e: unknown): string {
  if (typeof e === 'string') return e
  if (e instanceof Error) return e.message
  if (e && typeof e === 'object' && 'message' in e) {
    const m = (e as { message?: unknown }).message
    if (typeof m === 'string') return m
  }
  return String(e)
}
