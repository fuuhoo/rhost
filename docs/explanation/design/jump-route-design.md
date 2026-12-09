# 跳板路由设计方案

> description: 目标主机经跳板机连接的路由表、链解析、逐跳认证与主机密钥校验、direct-tcpip 与 shell 中继两种走法、管理界面与导入导出
>
> created: 2026-12-09 17:05:00
>
> updated: 2026-12-09 17:05:00
>
> author: [fubin](https://github.com/fubin)

---

章节目录：1. 设计目标与硬约束 · 2. 现状与动机 · 3. 数据模型 · 4. 链解析 · 5. 连接流程 · 6. 逐跳认证与主机密钥 · 7. shell 中继协议 · 8. IPC 与前端 · 9. 导入导出 · 10. 日志与可观测 · 11. 安全考量 · 12. 测试与验证 · 13. 限制与后续

## 1. 设计目标与硬约束

> scope: 本文覆盖「目标主机经跳板机（堡垒机）连接」的完整链路：路由表持久化、链解析、逐跳建连与认证、每跳独立的主机密钥校验、direct-tcpip 通道与 shell 中继两种走法、路由启停、导入导出、管理界面与连接表单接线。
> 边界：不覆盖 HTTP/SOCKS5 外连代理、SSH Agent 转发（`-A`）、本机侧 `ssh_config` 的 `ProxyJump` 语法解析、多主机同时会话的链路复用。
> 术语约定：界面文案统一称「**跳板路由**」（目标 → 跳板的一条路由）与「**跳板链**」（一条路由展开后的多跳序列）。代码标识符沿用英文 `jump`（`ssh/jump.rs`、`ssh/relay.rs`、`stores/jumps.ts`）。
> 关联代码：新增 `src-tauri/src/jump.rs`、`src-tauri/src/ssh/relay.rs`；改 `src-tauri/src/ssh/{session.rs,mod.rs}`、`src-tauri/src/{ipc.rs,config_io.rs,applog/events.rs}`、`frontend/src/stores/{jumps.ts,session.ts}`、新增 `frontend/src/components/wb/JumpRoutesPanel.vue` 与 `frontend/src/views/home/JumpRoutesView.vue`。

| 目标 | 量化口径 |
|---|---|
| 单跳建连额外开销 | 一次 SSH 握手 + 一次认证，无额外 TCP 往返（direct-tcpip 路径） |
| 多跳链长度 | 默认上限 = 路由表条数（`resolve_chain` 以 `routes.len()` 为上界），异常链判为过深 |
| 每跳凭据 | 跳板机与目标机各自独立：账号、私钥、口令、主机密钥策略均不共用 |
| 主机密钥 | 每一跳独立 TOFU：未信任即拒绝并弹确认，确认后按 (host, port) 落盘 |
| 中继启动超时 | 30s 内等不到中继程序接管标准输入输出即判失败，不无限等待 |
| 断链可见性 | 成环 / 跳板主机缺失在连接前判定，前端提示「跳板路由已失效」，不进入建连流程 |

## 2. 现状与动机

改造前的 Rhost 只有「直连」与「外部连接（单通道）」两种连接形态：目标主机必须在客户端可达，跨网段的机器只能靠用户在本地维护端口转发。常见诉求是「内网机器 → 跳板机 → 目标机」，并且堡垒机还常常不开放 TCP 转发、只给一个交互 shell。

对标产品 motty 的「跳板路由」：它把「目标 → 跳板」做成一张独立的路由表，路由可启停，目标机不必知道跳板机存在。Rhost 采用同样的数据模型，但把走法扩展到两种（§5.3）。

## 3. 数据模型

### 3.1 路由表（独立文件）

路由表与主机表分离，各自落盘：

| 文件 | 内容 | 落盘方式 |
|---|---|---|
| `connections.json` | 主机列表（含 `id` / `ip` / `port` / `user` / `keyPath`） | 原子写（临时文件 + rename） |
| `jump_routes.json` | 跳板路由表 | 原子写（临时文件 + rename） |

`StoredJumpRoute`（`jump.rs`，serde camelCase）：

| 字段 | 类型 | 含义 |
|---|---|---|
| `id` | string | 路由 ID（UUID v4） |
| `targetId` | string | 目标主机 id（`StoredHost.id`） |
| `jumpId` | string | 跳板主机 id（`StoredHost.id`） |
| `stopped` | bool | 停用：路由保留，新连接改走直连 |
| `viaShell` | bool | shell 中继模式（§7） |
| `relayPrelude` | string | 中继前在跳板机上敲入的命令（如切账号），一行 |
| `relayCommand` | string | 中继程序，默认 `nc %h %p` |

路由只引用主机 id，不复制主机地址与凭据：跳板机改了地址/账号，路由自动跟随。

### 3.2 会话内的跳板描述

`JumpSpec`（`ssh/mod.rs`）是「一次连接里某一跳」的完整描述，随 `SessionConfig.jump_chain` 传进后端：

```rust
pub struct JumpSpec {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,        // 密码 / 公钥
    pub host_key: HostKeyPolicy,  // 每一跳独立
    pub via_shell: bool,
    pub relay_prelude: String,
    pub relay_command: String,
}
```

## 4. 链解析

`jump::resolve_chain(routes, hosts, target_id)` 是纯函数（不碰 IO），返回目标机的跳板链，**按连接顺序：最外层在前**。

```
路由：t → j2，j2 → j1
链（连接顺序）：[j1, j2]
```

解析规则：

- `stopped` 的路由视为不存在：目标改走直连；
- 同一目标只允许一条路由，后写入的覆盖先写入的；
- 链走成环（含自环）判为 `ChainError::Cycle`；
- 路由指向的跳板主机已被删除判为 `ChainError::MissingJump`；
- 链长上界 = 路由表条数，超出判为 `ChainError::TooDeep`。

断链在前端表现为 `JUMP_CHAIN_INVALID:` 前缀错误：连接流程直接终止并提示「跳板路由已失效，请先修复路由」，不会带着一条坏链去建连。

## 5. 连接流程

### 5.1 总体

`connect_via_jumps`（`ssh/session.rs`）是所有连接（含直连）的统一入口，链为空时退化为直连 TCP：

```
第一跳：TCP 直连跳板机 → SSH 握手 → 认证
第 N 跳：经上一跳的通道 → SSH 握手 → 认证
目标机：经最后一跳的通道 → SSH 握手 → 认证
```

每跳的 `hop_config` 从目标会话配置派生：换地址、账号、凭据、主机密钥策略，清空 `jump_chain`（链内不再嵌套链）。

### 5.2 句柄保活

russh 的 `Handle` **不可 Clone**：认证后的跳板连接必须自己保活，否则通道随即失效。因此中间跳板句柄存为 `Arc<Mutex<Handle>>`，目标句柄原本就是同样结构；会话关闭时逐个 `disconnect`（`SshSession::jump_handles`）。

### 5.3 两条腿：direct-tcpip 与 shell 中继

每一跳的 `via_shell` 决定的是「**这台跳板通向下一节点的方式**」：

- `via_shell = false`：在跳板机上开 `direct-tcpip` 通道，通道字节流对下一跳而言与普通 TCP 无异，直接喂给下一跳的 SSH 握手；
- `via_shell = true`：跳板机只给 shell，改用终端字节流中继（§7）。

链的最后一跳到目标这一腿同样由最后一跳的 `via_shell` 决定——这一点在实现中修正过一次：原先只有「跳板→跳板」这一腿看 `via_shell`，最后一跳到目标始终走 direct-tcpip，导致「只给 shell」的堡垒机根本走不到目标。

## 6. 逐跳认证与主机密钥

跳板机与目标机**各自独立**认证、各自独立校验主机密钥：只校验目标机等于没校验中间跳板（中间人同样能改写后续流量）。

- 主机密钥策略沿用 `hostkey-verification-design.md` 的 TOFU 两阶段：首连 `HOSTKEY_UNKNOWN:` 失败 → 前端弹指纹确认 → 带指纹重试 → 落盘 `known_hosts.json`；
- 每一跳的 `known_hosts` 条目按 (host, port) 区分，跳板机与目标机各占一条；
- 错误上下文由 `with_jump_context` 补「第 N 跳」：`HOSTKEY_UNKNOWN` / `HOSTKEY_MISMATCH` 的前缀保持不变（前端据此弹框），指纹 payload 末尾追加第 4 段 `|jump=N|host=addr`，前端只取前三段 `algo|fingerprint|pubkey`；
- 私钥加密时按跳序号区分：`SshError::KeyEncryptedJump(n)`，前端弹的是「第 n 跳的口令」。

前端按跳序号缓存凭据（`jumpTrusts` / `jumpPassphrases`），确认第 N 跳后带该跳凭据重试整条链。

## 7. shell 中继协议

堡垒机不开放 TCP 转发时，只有一个交互 shell 可用。中继的做法是**把跳板机的终端变成下一跳的字节流**：

```
1. 开 session 通道 → 申请 PTY（xterm, 120×32） → 请求 shell
2. 写入前置命令（relayPrelude，可空，如 su - prod）
3. 写入：stty raw -echo -iexten && printf '%s%s\n' MOTTY <nonce> && exec nc <host> <port>; exit
4. 读通道直到出现 marker（marker 之前的字节是横幅、提示符与命令回显，全部丢弃）
5. marker 之后（含随后的 \r\n）即为下一跳的 TCP 字节流，在其上完成下一跳的 SSH 握手
```

设计要点：

- **marker 定位**：PTY 会回显输入，远端还会先吐横幅，不能假设第一个字节就是流数据。marker 用随机 nonce（`/dev/urandom` 取 8 字节，hex 编码）拼成 `MOTTY<nonce>`，远端之外无法伪造；
- **marker 不出现在命令回显里**：printf 的两个参数分写（`printf '%s%s\n' MOTTY <nonce>`），回显里是 `MOTTY <nonce>`（中间有空格），与查找用的 `MOTTY<nonce>` 不匹配；
- **marker 行尾换行不属于流数据**：PTY 把 `\n` 转成 `\r\n`，找到 marker 后要吃掉紧随的换行，否则下一跳握手会收到一个前导换行，报「invalid SSH version string」；
- **终端透明化**：`stty raw -echo -iexten` 去掉回显与行编辑，否则每个字节都会被回显一遍；
- **超时**：30s 内没等到 marker 判失败（远端 shell 慢或中继程序不存在时不能干等）。

中继程序默认 `nc %h %p`，`%h`/`%p` 会被替换成下一跳地址与端口；堡垒机自带的客户端（如 `ssh -W`、厂商的 `connect`）可以改这个字段。

## 8. IPC 与前端

### 8.1 IPC 命令

| 命令 | 入参 | 出参 | 说明 |
|---|---|---|---|
| `load_jump_routes` | — | `StoredJumpRoute[]` | 读整张路由表 |
| `save_jump_route` | `route` | — | 按 id 新增/覆盖；启停通过 `stopped` 表达 |
| `delete_jump_route` | `id` | — | 删除一条 |
| `resolve_jump_chain` | `targetId` | `JumpChainHop[]` | 解析目标机的跳板链（连接顺序）；断链返回 `JUMP_CHAIN_INVALID:` 前缀错误 |

删除主机时级联清理引用它的路由（`jump::remove_routes_for_hosts`），避免连接时才发现断链。

### 8.2 前端

- `stores/jumps.ts`：路由表与链解析的轻量 store；
- `components/wb/JumpRoutesPanel.vue`：按跳板机分组展示路由，行内可启停/编辑/删除，新建弹窗里目标与跳板都是**可搜索下拉**（`input + datalist`，可输入主机 id 过滤）；
- `views/home/JumpRoutesView.vue`：首页侧栏「跳板路由」入口（徽标显示路由数）；
- 连接表单（`NewConnectionModal.vue`）里的「跳板主机」字段直接写路由表：新增/编辑主机时同步维护对应路由，编辑态回填既有路由；
- 连接时（`stores/session.ts`）先 `resolve_jump_chain`，再逐跳收集凭据（钥匙串 → 弹框 → 回写），组装 `jumpChain` 随 `connect_ssh` 载荷下发。

## 9. 导入导出

跳板路由作为独立一节 `jump_routes` 参与配置导出（`config_io.rs`）：

- **导出**：`scope = full` 与 `scope = hosts` 都写入 `jump_routes` 节；节内只有主机 id 引用与中继参数，无凭据；
- **导入**：随主机一起消费。主机 id 冲突改名时，路由指向改名后的 id；引用不存在主机的路由被丢弃并计数（`jump_routes_dropped`）；与本地同 id 的路由以导入为准（`jump_routes_replaced`）；
- 路由表损坏属**非关键节**：整节跳过（`skipped`），其余节照常导入。

## 10. 日志与可观测

新增事件 `ssh.jump.hop`（target `ssh`），每跳一条：

```json
{"event_id":"ssh.jump.hop","msg":"经第 1 跳连接",
 "kv":{"index":1,"host":"127.0.0.1","port":2223,"user":"test","via_shell":true}}
```

`via_shell` 落在日志里，用于事后判断「这条连接走的是通道还是中继」。

## 11. 安全考量

- **中间跳板必须独立校验主机密钥**：否则攻击者控制跳板机即可改写后续全部流量；
- **shell 中继的等价性**：中继把终端变成裸 TCP 流，其安全性等同于跳板机自身——堡垒机只给 shell 本身就是把安全性交给了跳板机，Rhost 不额外放宽；
- **凭据不落路由表**：路由表只有主机 id；跳板机的私钥/口令仍走既有通道（钥匙串或临时弹框）；
- **导出不含凭据**：`jump_routes` 节没有口令与私钥路径。

## 12. 测试与验证

### 12.1 单元测试

- `jump.rs`：8 个用例——无路由、单跳、多级链顺序、停用视为直连、成环、自环、跳板缺失、同目标后写覆盖；
- `config_io.rs`：3 个用例——路由导出成节、导入时悬空路由丢弃、主机 id 改名后路由跟随；
- `ssh/relay.rs`：占位符展开与 marker 查找的纯逻辑。

### 12.2 端到端（`tests/ssh_jump_e2e.rs`）

测试床：两台容器 —— `rhost-jump-a`（宿主映射 2223，跳板）、`rhost-jump-b`（只在容器网络内可达，目标）。

| 用例 | 断言 |
|---|---|
| `jump_chain_direct_tcpip_reaches_target` | 经 direct-tcpip 通道连到目标机，目标机上的命令能回显标记 |
| `jump_chain_via_shell_relay_reaches_target` | 跳板机关掉 `AllowTcpForwarding`（只给 shell）后，经终端中继仍能连到目标机并回显标记 |
| `jump_target_not_directly_reachable` | 记录目标机在本机是否可直连（部分 Docker 实现会共享容器网络，此时只作提示，不作断言） |

### 12.3 手工验证

应用内实测（跳板机关闭转发、路由 `viaShell = true`）：

- 终端提示符为 `test@fff85753f89a:~$`（目标容器 B 的主机名），监控面板显示目标机内网地址 192.168.148.3；
- 应用日志 `ssh.jump.hop` 记录 `{"index":1,"host":"127.0.0.1","port":2223,"via_shell":true}`。

## 13. 限制与后续

- 中继只支持「一条腿一个 shell」：多级链里每一跳各自决定走法，语义清晰，但堡垒机的交互式菜单（不是简单 shell）无法自动中继；
- 中继要求跳板机上存在 `nc` 或等价工具，缺失时报「30 秒内未等到中继程序启动」；
- 路由表不支持「同一目标多条路由做故障转移」：同 id 覆盖，需要 failover 时暂用两条不同目标；
- 尚未支持 `ssh_config` 的 `ProxyJump` 语法导入；
- 跳板链上的连接不会复用：每次会话独立建链，长会话期间的跳板断链不会自动重建。
