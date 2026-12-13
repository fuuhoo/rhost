export type HostStatus = 'online' | 'idle' | 'offline' | 'warn'
export type HostColor = 'green' | 'blue' | 'cyan' | 'purple' | 'yellow' | 'red'
export type ViewStyle = 'list' | 'card' | 'grid' | 'compact'
export type ToastType = 'ok' | 'info' | 'warn' | 'err'

export type KeyType = 'ED25519' | 'RSA' | 'ECDSA'

export interface SshKey {
  id: string
  name: string
  type: KeyType
  bits: string
  comment: string
  fingerprint: string
  publicKey: string
  /** 私钥本地路径；仅导入公钥时为 null */
  privatePath: string | null
  passphrase: boolean
  /** ISO 时间字符串 */
  created: string
  /** ISO 时间字符串；从未使用为 null */
  lastUsed: string | null
  hosts: string[]
  tags: string[]
}

export type TunnelType = 'local' | 'remote' | 'dynamic'

/** SSH 端口转发规则（主机配置 · 端口转发分组） */
export interface TunnelRule {
  id: string
  type: TunnelType
  name: string
  enabled: boolean
  /** 监听地址；local/dynamic 为本地侧，remote 为远端侧 */
  bindHost: string
  bindPort: number
  /** 目标地址；仅 local / remote（dynamic 为 SOCKS5 代理，无目标） */
  targetHost?: string
  targetPort?: number
}

/** 隧道运行状态（后端 0x0A 状态帧 TunnelStatus，camelCase，见 ssh/tunnel.rs） */
export interface TunnelStatus {
  id: string
  type: TunnelType
  state: 'starting' | 'active' | 'error' | 'stopped'
  bindHost: string
  bindPort: number
  /** 实际监听端口（next 顺延 / 远端分配时不同于 bindPort） */
  boundPort: number
  targetHost?: string
  targetPort?: number
  activeConnections: number
  /** 本地→远端方向累计字节 */
  bytesUp: number
  /** 远端→本地方向累计字节 */
  bytesDown: number
  error?: string
}

export interface Host {
  id: string
  /** 连接类型：`ssh` / `vnc` / `rdp`（远程桌面走画布渲染，不开 PTY） */
  connType?: string
  user: string
  ip: string
  port: number
  os: string
  color: HostColor
  label: string
  tag: string
  status: HostStatus
  lat: number | null
  cpu: string
  mem: string
  uptime: string
  group: string
  /**
   * 最后保存时间戳（毫秒）：与后端 StoredHost.updatedAt 同源。
   * 主机列表按它倒序排列（最近添加/修改的排最前）；未落盘的记录（如浏览器 mock）
   * 没有该字段，排在最后。
   */
  updatedAt?: number
  /** SSH 端口转发规则列表（持久化在 StoredHost.extra.tunnels） */
  tunnels?: TunnelRule[]
  /** 登录密码：仅运行期内存缓存（落盘的 StoredHost 不含此字段，真源是系统钥匙串）。
   *  堡垒机外部连接的密码只来自链接，永不写入钥匙串。 */
  password?: string
  /** 公钥认证：私钥路径（存在时优先于 password，允许 ~ 前缀） */
  keyPath?: string
  /** 公钥认证：私钥口令（无口令为 undefined，会话内暂存） */
  keyPassphrase?: string
  /** 传输层保活间隔（秒）：undefined = 缺省 30s，0 = 禁用（持久化在 StoredHost.extra.keepalive） */
  keepalive?: number
  /** 连接建立总超时（秒，含 TCP 建连 + 握手 + 认证）：undefined = 缺省 30s，0 = 不限制（持久化在 StoredHost.extra.connectTimeout） */
  connectTimeout?: number
  /** 测试连接总超时（秒，含 TCP 建连 + 握手 + 认证）：undefined = 缺省 30s，0 = 不限制（持久化在 StoredHost.extra.testTimeout） */
  testTimeout?: number
  /** RDP 颜色深度（位）：32 / 16 / 8；undefined = 32 */
  rdpColorDepth?: number
  /** RDP 画质：true = 均衡（开启有损压缩），false/undefined = 高清 */
  rdpLossy?: boolean
  /** RDP 远端缩放：'match' = 匹配本机显示器，'100' = 100%（默认），其余为 DPI 档位（125~500） */
  rdpScale?: string
  /**
   * RDP 远端分辨率（固定尺寸）：写死了就按它来，不写就跟随画面区（1:1 直贴）。
   *
   * 判定只看这两个字段：都填 = 固定；都没填 = 跟随。
   * （早先还有个 `rdpFollowSize` 布尔位，语义是「固定但不指定尺寸」——
   * 那个位是旧表单的默认值留下的，会把远端钉死在 1280×800（实测最慢的一档），
   * 已废弃并从存储里移除。）
   */
  rdpWidth?: number
  /** RDP 远端分辨率（固定尺寸）：见 rdpWidth */
  rdpHeight?: number
  /** RDP 剪贴板是否与远端共享 */
  rdpClipboard?: boolean
  /** RDP 是否显示服务端自报的链路延迟 */
  rdpRtt?: boolean
  /** RDP 全屏时是否把远端铺到本机所有显示器 */
  rdpAllMonitors?: boolean
  /**
   * 堡垒机拉起的外部连接（不进主机列表、不落盘）：
   * terminal = `ssh://` 链接（只开 PTY 一条通道）；sftp = `sftp://` 链接（只开 SFTP 子系统）。
   * 该标记同时是所有"外部连接"门禁的判据：禁用钥匙串读写、历史会话、会话持久化、
   * 指标采集与端口转发等一切会额外开通道或留下痕迹的能力。
   */
  external?: 'terminal' | 'sftp'
}

/**
 * 后端持久化的主机配置（与 src-tauri/src/store.rs 的 StoredHost 对应）。
 * 不含运行时状态字段（status/lat/cpu/mem/uptime），密码存系统钥匙串不入此结构。
 */
export interface StoredHost {
  id: string
  connType: string
  user: string
  ip: string
  port: number
  os: string
  color: string
  label: string
  tag: string
  group: string
  keyPath: string | null
  /** 该连接类型的扩展表单字段（代理、跳板机、端口转发等） */
  extra: Record<string, unknown>
  updatedAt: number
}
