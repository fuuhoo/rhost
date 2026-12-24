import { ref } from 'vue'

/**
 * 全局密码弹窗：替代 window.prompt（Tauri WKWebView 下默认不可用）。
 *
 * 用法：
 *   const pw = await promptPassword('输入 root@1.2.3.4 的登录密码：')
 *   // 用户取消 → null；空密码 → ''
 *   const cred = await promptCredentials('请输入用户名与密码：', '需要用户名与密码', '原用户名')
 *   // 用户取消 → null；否则 { username, password }（用户名已 trim）
 *
 * 模块级单例：PasswordModal 组件绑定 visible/message/title 等状态，
 * 调用方通过 prompt() 拿 Promise，submit/cancel 时 resolve。
 */
const visible = ref(false)
const title = ref('请输入密码')
const message = ref('')
/** 输入框占位符：密码场景默认"输入登录密码"，私钥口令场景由调用方覆盖 */
const placeholder = ref('输入登录密码')
/** 需要同时填写用户名（桌面连接遇到 Apple 远程桌面这类账号+密码认证时） */
const needUsername = ref(false)
const username = ref('')
const usernamePlaceholder = ref('用户名（如 macOS 账号）')

let resolver: ((value: string | null) => void) | null = null
let credResolver: ((value: { username: string; password: string } | null) => void) | null = null

/** 关闭仍挂着的旧弹窗（以取消处理），保证同一时刻只有一个在等答案 */
function cancelPending() {
  if (resolver) {
    const r = resolver
    resolver = null
    r(null)
  }
  if (credResolver) {
    const r = credResolver
    credResolver = null
    r(null)
  }
}

export function promptPassword(
  msg: string,
  t = '请输入密码',
  ph = '输入登录密码',
): Promise<string | null> {
  cancelPending()
  needUsername.value = false
  username.value = ''
  message.value = msg
  title.value = t
  placeholder.value = ph
  visible.value = true
  return new Promise(resolve => {
    resolver = resolve
  })
}

/** 询问「用户名 + 密码」（桌面连接需要账号+密码认证而主机上没填用户名时） */
export function promptCredentials(
  msg: string,
  t = '需要用户名与密码',
  initialUsername = '',
  ph = '输入密码',
): Promise<{ username: string; password: string } | null> {
  cancelPending()
  needUsername.value = true
  username.value = initialUsername
  message.value = msg
  title.value = t
  placeholder.value = ph
  visible.value = true
  return new Promise(resolve => {
    credResolver = resolve
  })
}

export function submitPassword(value: string) {
  visible.value = false
  if (credResolver) {
    const r = credResolver
    credResolver = null
    r({ username: username.value.trim(), password: value })
    return
  }
  const r = resolver
  resolver = null
  r?.(value)
}

export function cancelPassword() {
  visible.value = false
  if (credResolver) {
    const r = credResolver
    credResolver = null
    r(null)
  }
  if (resolver) {
    const r = resolver
    resolver = null
    r(null)
  }
}

export const passwordPromptState = {
  visible,
  title,
  message,
  placeholder,
  needUsername,
  username,
  usernamePlaceholder,
}
