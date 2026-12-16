# 左栏主机指标采集设计方案

> status: P0–P4 已全部落地（2026-10-03）；100 会话压测、断连清理、Darwin 式无 procfs 降级均已 e2e/单测验证
>
> 日期：2026-10-03（2026-11-02 更新：面板由右栏迁至左栏，组件更名 MonitorPanel / MonitorPane，默认采集间隔 3s → 2s；同日再按 FinalShell 重排为「头部 / 文本行 / 资源横条 / GPU / 页签图表 / 磁盘表」六区，见 §2.2）
>
> scope: 工作台左栏（MonitorPanel → MonitorPane）全部远程主机指标的采集、传输、渲染与生命周期管理
>
> 关联代码：`src-tauri/src/ssh/{session,frame,manager}.rs`、`src-tauri/src/motd/mod.rs`、`frontend/src/components/wb/{MonitorPanel,MonitorPane}.vue`、`frontend/src/stores/session.ts`

## 1. 设计目标与硬约束

| 目标 | 量化口径 |
|---|---|
| 高性能 | 无 GPU 时单轮远端执行 P95 < 50ms；帧 payload < 4KB；本地解析 < 1ms |
| 低消耗 | **只有「当前活动 Tab + 左栏监控面板可见」的会话才采集**；面板折叠/窗口最小化时零 SSH 流量；Rhost 自身 CPU 增量 < 1%/活动会话 |
| 安全 | 零命令拼接、零远端落盘、零 sudo、零常驻进程；argv 不泄露；断连零残留 |
| 高并发 | 100+ 会话不雪崩：每会话单飞 + 全局信号量闸门 + 启动错峰 + watch 丢帧合并 |

必须遵守的既有项目约束：

- russh 原生 tokio 异步，**禁止** `spawn_blocking` 包装 SSH 读写；
- 每会话独立 `CancellationToken`，关闭/异常必须能取消全部后台任务；
- 终端流走每会话独立的 Tauri `Channel<Vec<u8>>` 自定义二进制帧（`1 字节类型 + 4 字节大端长度 + payload`），禁止用 Emitter/Event 传流；
- **严禁**解析/修改/拦截 PTY 字节流；指标采集必须走独立 exec 子通道，与终端通道物理隔离；
- 采集失败/超时/命令缺失一律静默降级，绝不影响 SSH 主连接（MOTD 采集已确立此原则）；
- SessionManager 使用 `Arc<RwLock<HashMap<session_id, Arc<SshSession>>>>`，uuid v4 生成会话 ID。

## 2. 指标分层与数据源

按变化频率分三层，决定采集节奏：

| 层 | 区块 | 频率 | 数据源（均为普通用户可读，Linux/procfs） |
|---|---|---|---|
| 静态 | 系统信息 | 连接时 **1 次** | `/etc/os-release`（PRETTY_NAME）、`uname -srm`、`nproc`、`/proc/cpuinfo`（model name 去重）、`/proc/uptime`、`date +%z %Z`、默认路由 iface/IP（MOTD 已有）、GPU 能力探测 |
| 动态 | CPU/内存/Swap、GPU、网络、进程 | 2–3s | `/proc/stat`（两次差值）、`/proc/loadavg`、`/proc/meminfo`（MemTotal/**MemAvailable**/SwapTotal/SwapFree）、`/proc/net/dev`（字节差值算速率）、遍历 `/proc/[0-9]*/stat`、`nvidia-smi --query-gpu`（AMD 回退 `rocm-smi`） |
| 低频 | 磁盘（挂载路径表） | **墙钟 60s 一次**（首帧立即采） | `df -PkT`（GNU/busybox 支持时附文件系统类型列，失败回退 `df -Pk`；POSIX、KB 精确值），仅滤零容量内核伪 fs 与容器注入单文件挂载，tmpfs/devtmpfs/overlay 全保留（全挂载点列表，对齐 FinalShell） |
| 动态（按需、低频） | 磁盘读写速率（整机 + 按服务） | **墙钟 30s 一次**（与主采集间隔无关），**仅「磁盘」页签可见时**；**独立一条 exec 通道**（自己的 30s 超时），见 §10 | `/proc/diskstats`（整块盘累计扇区）、cgroup v2 `/sys/fs/cgroup/system.slice/*/io.stat` 与 `user.slice/*/io.stat`（各 systemd 单元与容器 scope 的累计字节），见 §10 |

口径要点：

- **内存占用**用 `MemTotal - MemAvailable`（可回收 cache 不算占用），比 `free` 的 used 列更准确；需要精确字节值而非 `free -h` 的人类可读值。
- **CPU 使用率**必须两次采样差值：`1 - Δidle / Δ(total)`，单次快照无意义。
- **进程 CPU%** 用 `/proc/pid/stat` 的 utime+stime（字段 14/15）**两次采样差值 / 实际间隔** 计算。`ps aux` 的 CPU% 是进程生命周期均值，不可用；busybox `ps -o/--sort` 支持残缺，直接读 /proc 最稳（Alpine/嵌入式通用）。
- **进程名**取 `/proc/pid/stat` 第 2 字段 comm（内核给的可执行名），用「最后一个 `)`」切分（comm 可含空格/括号，是经典解析坑）；**不读 cmdline**——见安全章节。RSS = 字段 24 × page size。
- **网络速率** = `/proc/net/dev` 收发字节差 / 两次采样墙钟差。
- **磁盘**用 `df -PkT`（POSIX 标准 `-P` 单行记录、`-k` 输出 1K 块精确值；`-T` 附文件系统类型列，macOS/BSD 的 df 不支持时整体失败 → 脚本 `||` 回退 `df -Pk`，解析端兼容两种列布局）。全挂载点列表（对齐 FinalShell）：不按容量三元组去重——那会吞掉 btrfs 子卷与容器每层 overlay；只滤零容量内核伪 fs（total==0 兜底）与 /etc/hosts 等容器注入单文件挂载；tmpfs/devtmpfs/overlay 全保留，表体在前端内部滚动。
- **无 swap**（SwapTotal=0）时前端隐藏 Swap 进度条，而非显示 0%。

### 2.1 指标对照表（相对当前 Inspector 实现）

下表为接入真实采集后侧栏呈现的完整指标清单；「现状」列标注该指标在当前 Inspector 中的来源（界面缺失 / mock 或硬编码）。

| 区块 | 指标 | 数据源 / 采集口径 | 当前 Inspector 现状 |
|---|---|---|---|
| 系统信息 | 发行版 | `/etc/os-release` PRETTY_NAME | 取 `host.os` 配置值 |
| 系统信息 | 内核 / 架构 | `uname -srm` | 硬编码 |
| 系统信息 | 系统运行时长 | `uptime` 解析 | 硬编码「63 天 4 小时」 |
| 系统信息 | 时区 | `date +%z %Z` | 硬编码 |
| 系统信息 | CPU 型号（如 Intel Xeon Platinum 8469） | `/proc/cpuinfo` model name 去重 | 界面缺失 |
| 系统信息 | 服务器 IP | `ip route get 1.1.1.1`，回退 `hostname -I`（MOTD 已采） | 界面缺失 |
| 连接信息 | 当前用户（本连接登录账号） | **本地 `host.user`，无需远端采集**（SSH 认证即实际账号），与「认证」成组 | 原拟采 utmp 登录用户数，已弃用：容器无 `/var/run/utmp` 恒为 0、且在 PTY 前采集永远少算自己 |
| 资源监控 | CPU 利用率 / 核数 | `/proc/stat` 两次差值 / `nproc` | 随机数 + 硬编码 32 核 |
| 资源监控 | 1/5/15 分钟负载 | `/proc/loadavg` | 仅一个硬编码的 1 分钟值 |
| 资源监控 | 内存 used/total/% | `/proc/meminfo`，口径 `MemTotal - MemAvailable`，精确字节 | mock（used 列口径） |
| 资源监控 | Swap used/total/% | SwapTotal/SwapFree；SwapTotal=0 时隐藏 | 硬编码 128 MB / 2 GB |
| 网络 | 真实网卡名 + IPv4 | 默认路由 dev/src 字段 | 标题写死 eth0 |
| 网络 | 上传/下载速率 | `/proc/net/dev` 字节差值 ÷ 真实采样间隔（sparkline 保留） | 随机数 |
| 网络 | 累计收发字节 rxBytes/txBytes | `/proc/net/dev` | 界面缺失 |
| 网络 | 丢包/错误累计计数 | `/proc/net/dev` drop/error 列 | 显示无法采集的链路「丢包率 0.02%」 |
| 磁盘 | 全挂载点列表 + 可用容量 Avail | `df -PkT`/`df -Pk`，仅滤零容量伪 fs 与容器注入单文件挂载（tmpfs/devtmpfs 保留） | 4 条写死数据 |
| 磁盘 | 文件系统类型 fs（ext4/xfs/overlay） | `df -PkT` Type 列（无 -T 支持时为空、前端隐藏徽标） | 界面缺失 → 已补齐（路径右侧类型徽标） |
| 进程 | 进程总数 | `/proc/[0-9]*` 计数 | 显示 mock 数组长度 |
| 进程 | PID / 命令名 / CPU% | 遍历 /proc，utime+stime 两次差值，按 CPU 排序取 Top N；命令名只取内核 comm（不读 cmdline 防泄露密钥） | mock 数组 |
| 进程 | 进程 RSS 实际字节 | `/proc/pid/stat` 字段 24 × page size | mem 列为含义模糊的 mock 百分比 |
| GPU | 厂商能力探测 gpuVendor | 静态阶段探测一次（nvidia；后续 AMD rocm-smi） | 界面缺失 |
| GPU | 利用率 / 显存 / 温度 / 功耗 | `nvidia-smi --query-gpu`，字段与现有 `GpuItem` 对齐；无 GPU 自动隐藏 | 已建 UI，mock 数据 |

本期明确不新增：

- **链路丢包率 / RTT 持续探测**：主机自身采不到「到本机链路」的丢包率；RTT 沿用建连时单次值（持续刷新需走 SSH keepalive global request 计时，列入后续增强）。
- **GPU 进程列表**（哪张卡上跑着哪些 PID）：nvidia-smi 可取但解析重、敏感度高，列为二期可选项。

### 2.2 面板布局（2026-11-02 按 FinalShell 重排）

左栏自上而下六区，只动渲染层，采集门控与数据口径（§5.2、§2.1）不变：

| 区 | 内容 | 说明 |
|---|---|---|
| 连接头部 | 状态（五态圆点）+ 会话时长 → 主机名 → `IP 地址 + 复制` → `账号 · 认证方式 · RTT` → 「系统信息」整宽按钮 | 系统信息默认收起，展开为发行版/内核/架构/CPU 型号/时区/服务器 IP/登录时间键值表；运行时长移出到下一区 |
| 文本行 | `运行 <主机开机时长>`、`负载 <1/5/15 分钟>` | 纯文本行，不占用进度条位置 |
| 资源横条 | CPU / 内存 / 交换 各一行 | 标签在条外左侧，百分比在条内左、用量在条内右；填充半透明以保证条内文字对比；`SwapTotal=0` 时交换整行隐藏 |
| GPU | 每卡「利用率 + 显存」两条同款横条 | 温度/功耗作为条内右侧附注（温度语义色向强文本混合，避免压在填充上看不清）；无 GPU 主机整块隐藏 |
| 页签区 | 「网络」/「进程 · N」/「磁盘」三页签 | 网络=上传/下载双序列面积曲线（28 点环形数组、共用一个纵轴刻度、网卡名标在右上、0 落在图底）；进程=CPU Top 5 表；磁盘=整机读写速率 + 按服务速率表（可点表头排序，见 §10） |
| 磁盘表 | `路径 \| 可用 / 大小 \| 使用%` 密集表格 | 挂载点可达数十条（每容器一条 overlay），表体自身滚动（≤232px）不把面板撑长；使用率 ≥65% 黄、≥85% 红 |

## 3. 总体架构

```
前端                          后端(Rust)                      远端
─────                         ──────────                      ────
左栏监控可见且活动
  │ invoke start_metrics(sid, {intervalMs})
  │ 每 5s heartbeat ──────────► Collector::start
  │                            ┌─ tokio interval(+jitter)
  │                            │  ① 单飞检查(在飞则跳过本轮)
  │                            │  ② Semaphore 全局取牌
  │                            │  ③ 开 1 个 exec 通道 ──────► sh 执行打包脚本(≤10s 超时)
  │                            │  ④ marker 分段文本解析       cat /proc/* ...
  │                            │  ⑤ 与 prev 快照做差值 ◄────── 输出
  │                            │  ⑥ serde_json → Frame 0x06
  │                            ▼
  │            watch::Sender（只保留最新值，自动合帧）
  │                            │ forward task
  │  Channel 二进制帧 ◄─────────┘ （背压时 await，watch 已合并中间帧）
  │ shallowRef 整体替换 → 渲染
侧栏隐藏/断开/autoRefresh 关
  └ invoke stop_metrics 或心跳超时(30s，转为休眠等待恢复) → cancel collector，远端 sh 随 channel close 收 SIGHUP 退出
```

**明确不采用「远端常驻采样脚本 + sleep 循环」方案**：会在远端留下用户 `ps` 可见的常驻进程、依赖 sh 兼容、断连 kill 清理复杂、安全审计敏感。按需 exec 单次退出，sshd 自动回收（每轮一个 channel 的开销在毫秒级，可测），是低消耗与安全的更优解。

## 4. 后端设计

### 4.1 保留 SSH handle（前置改造）

当前 `SshSession::connect` 末尾 `drop(handle)`（`src-tauri/src/ssh/session.rs`），PTY 之外的 exec 能力随之释放。改造：

- PTY 打开前 `handle.clone()`（russh Handle 内部为 Arc，clone 廉价）；
- 以 `Arc<tokio::sync::Mutex<client::Handle<ClientHandler>>>` 存入 `SshSession`；
- 新增方法：

```rust
/// 在独立 exec 子通道执行采集脚本，返回 stdout+stderr 合并文本。
/// 与 PTY 通道互不影响；调用方负责超时与取消。
pub async fn exec_collect(&self, script: &str, timeout: Duration)
    -> Result<String, SshError>
```

内部 `lock().await.channel_open_session()` + `exec("/bin/sh -c …")` + drain。每会话动态阶段通道占用恒为 PTY×1 + exec×1 = 2，远低于 sshd `MaxSessions=10`。Mutex 仅串行化「开通道+下发」的短临界区，drain 在通道对象上进行，不长期持锁。

### 4.2 采集脚本：单通道打包 + marker 分段

一轮采集只开 **1 个 exec**（磁盘 IO 除外：它有独立脚本、独立 exec 通道与独立超时，见 §10.4）。
脚本为代码内置常量（`metrics/script.rs`），远端只做 cat/遍历，解析全部在 Rust 侧（可单测、远端 CPU 最小）：

```sh
/bin/sh -c '
echo @@STAT@@;  head -n1 /proc/stat
echo @@LOAD@@;  cat /proc/loadavg
echo @@MEM@@;   cat /proc/meminfo
echo @@NET@@;   cat /proc/net/dev
echo @@DISK@@;  df -Pk 2>/dev/null
echo @@GPU@@;   nvidia-smi --query-gpu=index,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit --format=csv,noheader,nounits 2>/dev/null
echo @@PROC@@;  for p in /proc/[0-9]*; do read -r a b rest < "$p/stat" 2>/dev/null && echo "$p $b $rest"; done
echo @@END@@'
```

> 段的顺序按「体积从小到大」排：轻量段在前、进程段（千级进程主机约 200KB）在后。
> 慢链路上 exec 会超时截断，只有前面的轻量段来得及传完——界面上至少 CPU/内存/
> 磁盘表是有数的。

- POSIX sh + `/proc/[0-9]*` glob，busybox/Alpine 通用；每条命令体外层统一 `/bin/sh -c`，兼容 fish/tcsh 用户 shell（沿用 MOTD 既有做法）。
- `@@DISK@@` 段按**墙钟 60s** 夹带（脚本接受参数控制是否跑 df），首帧跑一次。
- `nvidia-smi` 启动开销 100–300ms 是主要成本：静态阶段探测一次，无 GPU/无命令的主机**后续轮次不带 GPU 段**。
- 任意一段失败只导致该段本轮缺失，其余照常；各段均有「上一次有效值」缓存，缺失/空结果沿用上次、不把 0 或占位推给界面（整轮 exec 失败则不发帧，前端保留上一帧）；**总超时 10s 覆盖慢主机与高延迟链路**——一次 exec 至少要走「开通道 → 下发命令 → 收数据 → 等退出状态」几个来回，每个来回一个 RTT，实测 4.2 这台生产机 RTT 高达 1.5~1.8s，3s 的时限下**每一轮都超时**，界面会整片空白（远端脚本本身只要 0.2~1s，超时几乎全耗在往返上）；
- **截断输出照常解析**：各段按顺序输出，CPU/负载/内存/网卡排在最前，慢链路上超时
  往往只是后面的进程段没传完——整轮作废等于什么都不显示。实测 4.2 的链路吞吐会
  掉到 ~1KB/s（同一时刻服务端 7ms 就把 100KB 造好了，客户端收了 100 秒），
  这时能显示 CPU/内存/网卡就比什么都看不到强；唯独进程段是「每进程一行」，
  传一半 = 只看到一半进程，Top 榜会算歪，所以截断时整段丢弃、沿用上一帧的榜；
- 单引号转义复用 MOTD 的 `body.replace('\'', "'\\''")` 包装。

### 4.3 MetricsCollector 状态机（每会话一个）

```rust
struct MetricsCollector {
    cancel: CancellationToken,
    handle: Arc<Mutex<client::Handle<ClientHandler>>>,
    frame_tx: mpsc::Sender<Vec<u8>>,       // clone 会话帧队列，直接投递完整 0x05/0x06 帧
    prev: Mutex<Option<PrevSample>>,       // CPU ticks、各 iface 字节、pid→(utime+stime, ts)
    interval: Duration,
    last_heartbeat: AtomicInstant,
    disk_tick: AtomicU32,
}
```

- **单飞**：采集在同一个 loop task 内串行，上一轮未返回不发下一轮；慢轮天然跳过，不积压。
- **错峰**：start 时 `sleep(random 0–300ms)`，避免大量会话同时重连形成波峰。
- **超时**：每轮 `tokio::time::timeout(10s)`（含开通道/exec/收数据几个 RTT，见 §4.2）；超时即弃本轮并主动 `channel.close()`。
- **真实间隔**：速率 = 差值 / 两次采样墙钟差，前端后台 Tab 节流也不影响正确性。
- **合帧**：结果经 `tokio::sync::watch` 交给 forward task，只在 `changed()` 时发帧；IPC 阻塞期间的中间快照自动丢弃——指标是「最新值语义」，永不需要排队。
- **回收**：会话 disconnect → `cancel.cancel()` → collector 与所有 wait 立即终止，`prev` 随 drop 释放，无全局泄漏表。

### 4.4 三重生命周期保险

1. 显式 `stop_metrics`（侧栏隐藏 / autoRefresh 关 / 断开）；
2. **心跳续约**：前端每 5s 发 heartbeat，后端 30s 未收到则转入**休眠**等待恢复
   （不再直接停任务：前端心跳定时器可能被主线程任务拖出十几秒空档，
   一次超时就杀掉采集任务 → 面板永远停在「采集中」；心跳恢复即自动继续采集）；
3. collector 全部 `select!` 在会话 `CancellationToken` 上，断连必停。

全局兜底闸门：`once_cell` 全局 `Semaphore::new(24)` 限制同时在飞的 exec，配合前端门控（正常只有 1 个活动会话在采），属极端情况下的保险丝。

连续 exec 失败 3 轮时，该会话自动降级为 10s 慢轮询并继续重试，避免在故障主机上高频空转。

### 4.5 帧协议扩展（`ssh/frame.rs`）

新增两个类型，沿用 `[u8 type][u32 BE len][payload]`：

- `HostInfo = 0x05`：连接时 1 帧，在 MOTD 首帧之后、PTY Data 之前发出（mpsc FIFO 保序）；
- `Metrics = 0x06`：周期帧。payload 均为紧凑 JSON（传数值，不传格式化字符串）：

```jsonc
// 0x05 HostInfo
{
  "os": "Linux",
  "distro": "Ubuntu 22.04.4 LTS",
  "kernel": "5.15.0-113-generic",
  "arch": "x86_64",
  "cpuModel": "Intel Xeon Platinum 8469",
  "cores": 32,
  "timezone": "UTC+00:00",
  "iface": "eth0",
  "ip": "10.20.3.41",
  "procfs": true,
  "gpuVendor": "nvidia"          // "none" 或字段缺省时前端隐藏 GPU 区块
}
```

```jsonc
// 0x06 Metrics
{
  "seq": 42,
  "ts": 1759490000123,
  "cpu": { "util": 38.2, "load": [0.42, 0.38, 0.31] },
  "mem": { "total": 8372371456, "avail": 5012345600,
           "swapTotal": 2147483648, "swapFree": 2013265920 },
  "net": { "rxRate": 4812345, "txRate": 1258304, "rxBytes": 0, "txBytes": 0 },
  "disks": [
    { "mount": "/", "fs": "ext4", "total": 83783942144, "used": 30491234304, "pct": 36 }
  ],
  "procs": {
    "total": 187,
    "top": [ { "pid": 1204, "name": "nginx", "cpu": 12.4, "rss": 32546816 } ]
  },
  "gpus": [
    { "index": 0, "util": 34, "memUsed": 8413184, "memTotal": 25769803776,
      "temp": 56, "power": 182, "powerLimit": 450 }
  ],
  // 仅「磁盘」页签可见时出现（见 §10），未订阅则整个字段缺省
  "io": {
    "read_rate": 1048576.0, "write_rate": 524288.0, "services_supported": true,
    "services": [
      { "name": "postgresql.service", "kind": "svc", "read": 917504.0, "write": 393216.0 },
      { "name": "my-app", "kind": "ctr", "read": 131072.0, "write": 65536.0 }
    ]
  }
}
```

Tauri 命令（注册于 `lib.rs` 的 `invoke_handler`，经 SessionManager 按 sid 取 `Arc<SshSession>`，复制 Arc 后释放读锁，不持锁 await）：

| 命令 | 作用 |
|---|---|
| `start_metrics(session_id, opts)` | 启动/重置该会话 collector（幂等），opts 含 intervalMs |
| `stop_metrics(session_id)` | 停止并释放 collector |
| `metrics_heartbeat(session_id)` | 续约 last_heartbeat |
| `metrics_procs_full(session_id, on)` | 进程弹窗订阅：打开才随帧推全量进程 |
| `metrics_io_on(session_id, on)` | 磁盘页签订阅：打开才采集磁盘 IO（独立 exec 通道，墙钟 30s 一次；状态存在会话上，面板折叠重启 collector 后仍生效） |

## 5. 前端设计

### 5.1 Store 按会话隔离（修现状缺陷）

现有 `metrics` 是全局单例 reactive，**多 Tab 切换会串数据**。改为：

```ts
const hostInfoMap = new Map<string, HostInfo>()              // 静态，缓存到断连
const metricsMap = shallowRef(new Map<string, Metrics>())    // 动态快照，整体替换
const activeMetrics = computed(() => metricsMap.value.get(activeSessionId.value))
```

- `shallowRef` 整体替换快照，避免每 2s 对数百个字段建响应式代理；
- sparkline 维持定长 28 点环形数组；
- 切 Tab 先显示该会话上次快照（不闪 N/A），断线冻结最后一帧；
- 帧解析在现有 Channel 二进制帧分发处增加 `0x05 / 0x06` case；
- 现有 `GpuItem` mock 结构字段已与 0x06 的 `gpus[]` 对齐，接通时仅替换数据源。

### 5.2 可见性门控（零消耗的关键）

以下条件全部满足才 start，任一变化即重新评估：

- `activeSession.state === 'online'`；
- `monitorVisible === true`（左栏折叠不采）；
- 监控面板滚动容器在视口内（IntersectionObserver，沿用状态栏内存监控的成熟模式）；
- `document.visibilityState === 'visible'`（最小化/切别的 App 暂停，恢复时立即补采一帧）；
- `autoRefresh === true`。

**后台 Tab 的会话永不采集**——这是高并发下消耗不随 Tab 数线性增长的根本。轮询间隔进全局设置（沿用 settings.ts 数据驱动面板模式），默认 2s（对齐 FinalShell），范围 1–10s。

## 6. 安全设计（清单）

1. **零注入面**：脚本是固定常量，SessionConfig 任何字段（host/username/备注）都不拼接进命令；`$USER` 等变量一律在远端展开。
2. **零新增攻击面**：复用已认证加密 SSH 通道，不开新端口、不存新凭据、不需要 sudo；所有数据源（procfs、df、nvidia-smi）均为普通用户只读。
3. **零远端写入/残留**：脚本经 exec argv 传入（不像 `.ri-xxx` 需要落 /tmp），无临时文件；单次执行退出，sshd 回收；断连 channel close → SIGHUP/SIGPIPE，远端零残留（需 e2e 验证 `pgrep` 为空）。
4. **防 argv 泄密**：进程名只取内核 comm，不读 `/proc/pid/cmdline`（`mysql -pxxx` 一类密钥不会出现在侧栏）。
5. **渲染安全**：Vue <code v-pre>{{ }}</code> 插值自动转义，远端字符串（发行版名/挂载点/进程名）一律不使用 v-html。
6. **信息出口**：指标只含系统统计；日志仅记录采集计数与耗时，不打 payload；错误不回显远端原始敏感内容。
7. **自限反冲**：单飞 + 信号量 + 10s 超时 + 心跳 + CancellationToken 五重边界，慢主机/异常 sshd 不会拖垮 Rhost 或耗尽 fd。

## 7. 降级兼容矩阵

| 场景 | 行为 |
|---|---|
| 无 /proc（macOS/BSD 主机） | HostInfo 标 `procfs:false`，动态区块显示「暂不支持」（二期可补 sysctl/ps 通道） |
| busybox/Alpine | glob + read + head/cat 全可用；无 nvidia-smi 则 gpus=[]，GPU 区块隐藏（已做 v-if） |
| 无 swap | swapTotal=0，Swap 条隐藏 |
| df 段/GPU 段缺失 | 磁盘保留上一次数据；GPU 区块隐藏 |
| 首轮无 prev 快照 | CPU/网络速率/进程 CPU 显示 0 或「—」，第二轮起正常 |
| exec 连续失败 3 轮 | 自动降级 10s 慢轮询并继续重试 |
| WebView 崩溃/刷新 | 30s 心跳超时后采集任务休眠（不自杀）；前端回来心跳即自动恢复采集 |
| cgroup v1 且无 blkio 控制器 | `services_supported=false` + 原因「该主机使用 cgroup v1，未启用 blkio 控制器」；磁盘页签只显示整机速率（v1 有 blkio 时照常可用，见 §10.2.2） |
| cgroup v2 但无 systemd 层级（容器内 namespace 隔离 / 非 systemd 发行版） | 原因「该主机无 systemd 服务层级（容器或非 systemd 系统）」；只显示整机速率 |
| cgroup v2 有 systemd 层级但 io 控制器未委派 | 原因「该主机 cgroup 未启用 io 控制器」；只显示整机速率 |
| 设备计数器回退（容器重建、cgroup 被清） | 该服务/设备速率记 0，不出现负值；服务消失即从榜上移除 |

## 8. 落地阶段

| 阶段 | 内容 |
|---|---|
| P0 | `session.rs` 保留 handle；新建 `src-tauri/src/metrics/`（mod.rs / script.rs / parser.rs）；frame.rs 增加 0x05；系统信息区块先去 mock |
| P1 | Collector + watch + 0x06 帧 + 三个 Tauri 命令；CPU/内存/网络/磁盘/进程全链路；前端 store 会话隔离与可见性门控 |
| P2 | nvidia-smi/rocm-smi 采集与能力探测，接通已完成的 GPU 区块 |
| P3 | 设置项、心跳、全局信号量、Darwin 降级、失败退避 |
| P4 | parser 单测（comm 含空格/括号、多网卡、overlay）；docker sshd（Debian/Alpine）e2e：首帧顺序、断连残留=0；100 会话模拟压测验证信号量与错峰 |

> 落地备注（2026-10-03）：P0–P4 全部完成。间隔设置做成 1/2/3/5/10s 下拉（默认 3，热生效）；Darwin 未写专用代码，由「段缺失即降级」天然覆盖并补单测固化；100 会话压测用例 `ssh_metrics_100_sessions_gated` 标 `#[ignore]`（连接风暴会触发 sshd MaxStartups、干扰并行用例），以 `cargo test --test ssh_e2e -- --ignored --test-threads=1` 显式运行。

### 验收红线

- 无 GPU 单轮 P95 < 50ms；
- 0x06 payload < 4KB；
- 活动会话 Rhost CPU 增量 < 1%；
- 断连后远端残留采集进程为 0；
- 侧栏隐藏时该会话 SSH 抓包无 exec 流量；
- 100 会话场景下启动峰值 exec 并发 ≤ 24，无任务积压。

> 实测（busybox 容器 rhost-test-sshd，aarch64，100 会话）：
> 启动峰值 exec 并发 **= 24**（打满信号量、闸门真实削峰）；100/100 会话在 **1.31s** 内全部收到首帧（无饥饿/积压）；
> 0x06 最大 payload **733B**（< 4KB）；100 会话全部 shutdown 后在飞 exec 归零；
> 单会话未 stop 直接 shutdown 后不再产生任何 0x06 帧（`ssh_metrics_cancelled_on_shutdown`）。
> 「侧栏隐藏零 exec 流量」由前端门控单飞状态机保证（target=null 即 stop），未做抓包级自动化。

## 9. 测试资产

沿用项目已有 docker sshd 容器：

- `docker/debian-sshd`（rhost-test-sshd-debian，127.0.0.1:2223，test/rhost123）：完整 procfs + lastlog；
- 建议新增 Alpine 容器：验证 busybox/无 GPU/无 lastlog 降级路径；
- e2e 入口：`src-tauri/tests/ssh_e2e.rs`，新增采集帧序、断连清理用例。

## 10. 磁盘读写速率（2026-12-14 扩展）

> status: 已落地（整机 + 按服务），单测覆盖解析/差值/截断；真机 Linux（6.18 / cgroup v2）验证过采集段输出
>
> scope: 左栏「磁盘」页签的整机读写速率与按服务排序表；数据源、口径、按需订阅与降级

### 10.1 目标

| 目标 | 口径 |
|---|---|
| 看得到盘在读写 | 整机读/写速率（bytes/s），与网络曲线同一「两次采样差值」口径 |
| 看得到谁在读写 | 按 **systemd 服务 / 容器** 归并的速率表，可点表头按 读 / 写 / 合计 / 名称 排序 |
| 不违背安全与成本红线 | 零 sudo、零远端落盘、普通用户可读；**只在页签可见时**多采一段，常态零开销 |

### 10.2 为什么不用 `/proc/<pid>/io`

`/proc/pid/io` 走 ptrace 语义鉴权：普通登录用户读**别人的**进程一律
`Permission denied`（实测 WSL Ubuntu / yama=1：读 `/proc/1/io` 被拒，读自己派生的
子进程可读）。而 nginx / postgres / docker 守护进程恰恰都是 root 或其专用用户跑的，
按进程聚合会把「服务读写」做成一屏 0，正好毁掉「按服务排序」这个诉求。

cgroup v2 的 `/sys/fs/cgroup/system.slice/<unit>/io.stat` 是 `-r--r--r--`
（任何用户可读），且**天然按子树汇总**，systemd 单元与 docker/podman 容器 scope
都在同一层，一次 glob 就能全部拿到。

### 10.2.1 能力判定：三种降级要分清

「能否按服务统计」不能用「`system.slice` 目录存在与否」判定——那会把三类完全
不同的主机显示成同一句「不支持」，用户无从判断是主机不支持还是采集失败：

| 环境 | 判据 | 界面显示 |
|---|---|---|
| cgroup v2 且能读到 `io.stat` | `cgroup.controllers` 存在 + 至少一个 `io.stat` | 正常显示服务榜 |
| cgroup v2 但无 systemd 层级 | 有 `cgroup.controllers`、无 `system.slice` | 「该主机无 systemd 服务层级（容器或非 systemd 系统）」 |
| cgroup v2 有 systemd 层级但 io 控制器未委派 | 有 `system.slice` 却读不到任何 `io.stat` | 「该主机 cgroup 未启用 io 控制器」 |
| cgroup v1 且无 blkio 控制器 | 无 `cgroup.controllers`、无 `/sys/fs/cgroup/blkio` | 「该主机使用 cgroup v1，未启用 blkio 控制器」 |

版本判定看 `/sys/fs/cgroup/cgroup.controllers` 是否存在（cgroup v2 统一层级的
标志），**不看** `system.slice` 目录——容器内 cgroup namespace 隔离后看不到它，
非 systemd 发行版也没有，据此判定会把两者误判成 v1。`unsupported_reason`
随帧下发，界面直接显示原文。

### 10.2.2 cgroup v1 也要能用（CentOS 7 / RHEL 7）

4.3 呼和浩特（CentOS 7.9 / 内核 3.10.0-1160.el7 / 纯 cgroup v1）最初被判成
「不支持」——它只有 cgroup v1，没有 v2 统一层级。但 v1 的 **blkio 控制器**同样
记录每服务的读写字节，丢掉它等于白扔一半的生产机。

**真机实测（4.3 / CentOS 7.9）暴露三个坑，全部据实际输出修正**：

| 坑 | 实际现象 | 修正 |
|---|---|---|
| 文件格式不同 | `blkio.io_service_bytes` 是 `Total <字节>` **单列**（读写不可拆分），不是 `<maj:min> Read/Write <字节>` | awk 认两种格式；只有 `Total` 时读写各算一半，并带 `total=` 标记 |
| 聚合层混入 | `blkio/{docker,system.slice,user.slice,machine.slice}/` 都是**聚合层**（汇总其下所有子 cgroup），扫到会与子服务重复计数 | 只扫叶子目录 `blkio/*/*/`，聚合层不扫 |
| blkio 未启用 | 该机每个文件都是 `Total 0`——blkio 段能列出 346 个服务名却全是 0 | 「有服务但全零」也转进程级兜底（看着像服务真没在读写，比「不支持」更误导） |

v1 分支读 `/sys/fs/cgroup/blkio/<service>/blkio.io_service_bytes`，脚本侧用 awk
归一成与 v2 一致的 `rbytes=`/`wbytes=`，解析端只认一种行格式。

**进程级兜底**（blkio 没产出服务、或计数全为 0 时启用）：

- **PID → 服务映射不 fork `systemctl`**：`systemctl status <PID>` 每次都要
  D-Bus 往返、且 PID 会漂移；直接读 `/proc/<pid>/cgroup` 的 blkio 行，v1 下它
  直接给出 `/system.slice/nginx.service` 这样的路径，任何用户可读；
- **blkio 行是 `/` 时回退到 `name=systemd:` 行**：进程位于根 cgroup 时 blkio 行
  就是 `/`（实测 600 个进程里大量如此），直接跳过会把所有进程都丢掉；
- **IO 口径取 `read_bytes`/`write_bytes`**（物理 IO，和 `/proc/diskstats` 同
  口径），不用 `rchar`/`wchar`（含页缓存，量级会虚高好几倍）；
- 同一服务有多个进程（nginx master + workers）时按路径累加；
- **口径局限要在界面上说明**：`/proc/<pid>/io` 按 ptrace 语义鉴权，普通用户读
  别人的进程一律 `Permission denied`，所以进程级统计**只能覆盖当前登录用户
  可见的进程**，root 服务（nginx/postgres 以 root 跑的那些）读不到。界面上
  标注「进程级统计」并给出悬浮说明，不让用户误以为看到的是全量。

**优先级**：`v2 io.stat` > `v1 blkio` > 进程级兜底。
`services_source` 字段随帧下发（`v2` / `v1` / `proc`）供前端区分口径。

### 10.3 数据源与口径

| 指标 | 数据源 | 口径 |
|---|---|---|
| 整机读/写速率 | `/proc/diskstats` 第 3 / 第 7 列（`sectors read` / `sectors written`）× 512 | 只累加**整块物理盘**（`sd*`/`hd*`/`vd*`/`xvd*`/`nvmeXnY`/`mmcblkX`），排除分区与 `loop*`/`ram*`/`dm-*`/`md*`：否则同一笔 IO 会被「盘 + 分区」或「dm + 底层盘」重复计入 |
| 按服务读/写速率 | v2：`system.slice/*/io.stat` 与 `user.slice/*/io.stat` 的 `rbytes`/`wbytes`；v1：`blkio/*/blkio.io_service_bytes`（awk 归一） | 同一 cgroup 多设备按路径累加；速率 = 与上一采集轮的差值 ÷ 真实墙钟差；容器 scope（`docker-`/`cri-containerd-`/`libpod-`）或 v1 的纯 hex 目录，名称优先取 `docker ps` 缓存，查不到退 12 位短 ID，与进程页签的容器徽标一致。`user.slice` 一并扫：用户级 systemd 服务与 rootless podman 的 scope 在这层，只扫 `system.slice` 会漏 |
| 服务榜 | 后端 | 按合计降序截断到 **12 条**（`TOP_IO_SERVICES`，「长名字 + 大速率」最坏约 1.5KB，守住 4KB 帧红线，单测 `payload_stays_within_frame_budget` 钉住）；合计相同按读降序、再按名称升序，帧间不抖 |

### 10.4 按需订阅与独立采集（成本边界）

磁盘读写是**独立的一条 exec 通道**：`metrics_io_on(session_id, on)` 打开后，
collector 单独执行 `io::IO_SCRIPT`（自带 `@@IO@@`/`@@IOSVC@@`/`@@IOPROC@@`/`@@IOEND@@`
标记），**不夹带在主采集脚本里**：

```sh
echo @@IO@@;     cat /proc/diskstats
echo @@IOSVC@@;  if [ -f /sys/fs/cgroup/cgroup.controllers ]; then echo io:v2; \
                   if [ -d /sys/fs/cgroup/system.slice ]; then echo io:units:yes; else echo io:units:no; fi; \
                   for base in /sys/fs/cgroup/system.slice /sys/fs/cgroup/user.slice; do \
                     for f in "$base"/*/io.stat; do [ -r "$f" ] || continue; \
                       d=${f%/io.stat}; echo "io:${d#/sys/fs/cgroup}"; cat "$f"; done; done; \
                 else echo io:v1; \
                   # v1：blkio 叶子目录清单喂给**一个** awk（不再逐文件 fork），
                   # 计数全 0 时只输出 io:blkio:zero，转进程级兜底
                   ... | awk '{ ... }'; fi
echo @@IOEND@@
```

- **为什么独立**：IO 段在服务多/进程多的主机上要 0.5~2s（4.2 实测 1729 进程 +
  460 个 blkio 文件），夹在主脚本里会把整轮拖过轮超时 → 整帧被丢 → 界面一直
  停在「采集中」。独立后它有自己的超时（`IO_TIMEOUT = 30s`），失败也只影响 IO
  区块，不牵连 CPU/内存/网络；
- **执行时机**：在**主帧发出之后**做，不拖慢主帧节奏；IO 数据晚一两秒到无所谓；
- 开关存在 `SshSession` 上（不是 collector 句柄上）：左栏折叠会让 collector 重启，
  开关若随任务丢弃，重新展开时页签还在却采不到数据；
- **墙钟 30s 一次**（`IO_SAMPLE_INTERVAL`，与主采集间隔无关）：主采集间隔可配
  1~10s，按「每 N 轮」折算会被放大（间隔 10s 时每 15 轮就是 150s，用户看到的是
  「一直是采集中」）。`io.stat` 是逐服务读小文件（systemd 主机几十个服务就是几十次
  open/read），每轮都采在服务多的主机上是实打实的远端开销；而「谁在读写」变化很慢，
  30s 一次足够发现问题。速率按两次采样的**真实墙钟差**换算，低频不影响正确性；
- **首次订阅立即采一次**（不等满 30s）；退订后清零计时，重新订阅同样立即采；
- 脚本瘦身：blkio 段与进程级兜底段各只 fork **1 个 awk**（文件/pid 清单由 shell
  喂给 awk，awk 自己 open/read），4.2 上原先 460 + 1729 次 fork ≈ 1.5s，现在
  两次 awk 读完；blkio 计数全为 0 时只输出 `io:blkio:zero` 标记并跳过几百个空
  服务行，直接转进程级兜底；
- **进程级兜底在远端按 cgroup 路径加总**：输出从「每进程一行」（4.2 上 1248 行
  ≈ 90KB）缩到「每服务一行」（155 行 ≈ 13KB）。慢链路上这个 7 倍差距决定了
  IO 区块能不能传得完（解析端本来就按路径累加，结果完全一致）；
- **容器名称兜底查询**：主采集脚本的 `@@DOCKERNAMES@@` 段排在约 200KB 的进程段
  之后，慢链路上主轮超时截断时永远传不到（4.2 实测 `docker_names` 一直为空，
  IO 榜只能显示 12 位短 ID）。IO 采样若发现服务里还有「是容器但名称缓存查不到」
  的条目，collector 单独执行一次只含名称段的轻量 exec（`docker ps --no-trunc`，
  4.2 上 104 个容器约 9KB，`NAMES_FETCH_TIMEOUT = 20s`）并缓存复用（失败按
  60s 冷却重试），成功后置 `docker_names_loaded`，主轮不再重复带名称段；
- 未订阅时完全不开这条通道，采集开销为 0；
- `io` 字段在未订阅的帧里整个缺省（`skip_serializing_if`），老前端读不到就当没有，
  向后兼容；IO 采集失败只保留上一次结果（界面不闪空），且不影响其它区块；
- 弹窗订阅期间**榜单与全量同时下发**（`services` 12 条 + `all` 全量）：侧栏在
  弹窗打开期间照样看得见「谁在读写」，不会退化成「当前无服务读写」；全量开关
  万一卡住（关闭时序问题）也只是多带一份全量，侧栏不受影响；
- IO 采集结果**单独发一帧**（帧上带 `io_only` 标记）：主帧不等 IO，IO 数据晚
  一两秒到无所谓；前端据此不推进网络 sparkline（同一个采样点不能记两次）；
- 独立脚本的输出缺 `@@IOEND@@` = 被超时截断 → 整次采样作废（半截数据算速率是错的）。

### 10.5 前端

「磁盘 IO」页签（`MonitorPane.vue`，与网络/进程同区）：

- 顶部：整机 `读 / 写` 速率（`fmtRate`，带 `KB/s`/`MB/s`）；
- 表头四列：`服务` / `读/s` / `写/s` / `合计`，点表头排序（合计默认降序，
  名称默认升序，同列再点翻转）；单元格用紧凑单位（`K`/`M`），0 显示 `—`；
- 服务名前带徽标：只有容器带 `容器` 徽标（systemd 单元名以 `.service` 结尾已能
  区分，没必要每行都占位）；
- `services_supported=false` 时只留整机速率，并显示后端给的 `unsupported_reason`
  原文（见 §10.2.1 三种降级）。

页签右上角有展开按钮（同进程页签），点开是 **磁盘 IO 弹窗**（`DiskIoModal.vue`）：

- 全量服务表（不受侧栏 12 条榜单截断）：全量列表由 `metrics_io_full` 按需订阅，
  打开期间下发、关闭即退订，常态帧体积不受影响；
- 弹窗速率用**显式单位**（`B/s`、`KB/s`、`MB/s`、`GB/s`），侧栏的紧凑写法在宽空间
  里反而难读；
- 表头 `服务` / `读取速率` / `写入速率` / `合计` 同样可点排序；服务名可点击复制。

### 10.6 验收与已知边界

- 单测：`metrics::io::tests::*`（整盘过滤、真实 6.18 diskstats 列序、真实 cgroup v2
  行、三种降级各自的原因、v1 `Total` 单列格式、blkio 全零转兜底、计数器回退、
  top-N 截断、容器命名回退（含 v1 `/docker/<id>` 路径与「无名容器」补查判定）、
  帧体积预算；独立脚本的 marker 完整性、**每段只 1 个 awk**、截断输出作废、分段解析）；
- 真机 e2e：`src-tauri/tests/io_capture_e2e.rs`，用 `RHOST_E2E_*` 指向任意真实
  主机跑一次采集并断言「有明确结论」（要么支持且能列服务，要么给出降级原因）；
  密码可从系统钥匙串按主机 id 取，复刻应用的真实凭据路径。
  实测：4.3 / CentOS 7.9 → `source=proc`，109 个服务、108 个有实际 IO；
  4.11 / Ubuntu 24.04 → `source=v2`，49 个服务、31 个有 IO；
- 采集段在真机 Linux（WSL2 / 6.18 / cgroup v2，含 docker scope）跑通，marker 与
  `io.stat` 路径格式已核对；
- 未做（后续可选）：K8s 等更深层嵌套 slice（当前只列 `system.slice` 下一层，
  `kubepods.slice/...` 这类不会单独成行）；按设备（`sda`/`nvme0n1`）分列；
  服务榜溢出 12 条后的「全部服务」弹窗（可复用 `ProcModal` 模式）。
