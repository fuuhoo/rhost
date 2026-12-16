//! 磁盘读写速率：整机设备（`/proc/diskstats`）与按服务（cgroup v2 `io.stat`）。
//!
//! 为什么按服务不用 `/proc/<pid>/io`：该文件按 ptrace 语义鉴权，普通登录用户读
//! 别人的进程一律 `Permission denied`，于是 nginx/postgres 这类以 root 跑的服务
//! 会恒显示 0，正好把「按服务排序」做废。cgroup v2 的 `io.stat` 是
//! `-r--r--r--`（任何用户可读）且天然按子树汇总，systemd 单元与 docker/podman
//! 容器 scope 都能覆盖，不需要 sudo。
//!
//! 口径要点：
//! - 整机速率只累加整块物理盘（`sda`/`vda`/`nvme0n1`/`mmcblk0`…），排除分区与
//!   loop/ram/dm/md：否则同一笔 IO 会被「盘 + 分区」或「dm + 底层盘」重复计入；
//! - 服务速率 = 本轮与上轮 `rbytes`/`wbytes` 差值 ÷ 两次采样墙钟差，计数器回退
//!   （容器重建、cgroup 被清）按 0 处理，不出现负速率；
//! - 主机不是 cgroup v2（无 `system.slice`）时 `services_supported=false`，
//!   前端只显示整机速率并注明原因，不拿 0 假装「服务都没读写」。
//!
//! 采集由 [`IO_SCRIPT`] 提供：**独立一条 exec 通道**执行——不再与 CPU/内存/网络
//! 挤在同一条脚本、同一个 3s 轮超时里（IO 段在服务多/进程多的主机上要 1~2s，
//! 夹带进去会把整轮拖到超时、整帧被丢）。只在磁盘 IO 页签可见时运行
//! （见 collector 的 io 订阅开关），常态零开销。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::container_name_for;

/// `/proc/diskstats` 的扇区单位固定 512 字节（与内核 `diskstats_show` 一致）
const SECTOR_BYTES: u64 = 512;
/// 服务榜条数上限：左栏窄，按合计降序只推前 N 条（与 TOP_PROCS 同一取舍）。
/// 12 条在「长名字 + 大速率」最坏情况下约 1.5KB，给 0x06 帧 4KB 红线留足余量
/// （见 `payload_stays_within_frame_budget`）；溢出部分留给后续的服务弹窗。
pub(crate) const TOP_IO_SERVICES: usize = 12;

/// 磁盘 IO 采样间隔（墙钟）：**30 秒一次**，与主采集间隔无关。
///
/// 为什么按时间而不是按轮次：主采集间隔是用户可配的 1~10s，按「每 N 轮」折算会
/// 被放大——间隔 10s 时每 15 轮就是 150s 才采一次，用户看到的是「一直是采集中」。
/// 改成按墙钟计时后，间隔再大也稳定在 30s。
///
/// 为什么低频：`io.stat` 是逐服务读小文件（systemd 主机几十个服务就是几十次
/// open/read），整机 `diskstats` 也要读一遍——每轮都采在服务多的主机上是实打实的
/// 远端开销，而「谁在读写」这个信息本身变化很慢，30s 一次足够发现问题。
/// 速率按两次采样的**真实墙钟差**换算，低频不影响速率的正确性。
pub(crate) const IO_SAMPLE_INTERVAL: Duration = Duration::from_secs(30);

/// 磁盘 IO 采集脚本：**独立一条 exec 通道**执行（不夹带在主采集脚本里）。
///
/// 独立的原因：这段脚本在服务多/进程多的主机上要 0.5~2s（4.2 实测 1729 个进程
/// + 460 个 blkio 文件），夹带进主采集脚本会把整轮拖过 3s 超时 → 整帧被丢 →
/// 界面一直停在「采集中」。独立后它有自己的超时（collector 的 `IO_TIMEOUT`），
/// 失败也只影响 IO 区块，不牵连 CPU/内存/网络。
///
/// 段标记：
/// - `@@IO@@`：整机 `/proc/diskstats`；
/// - `@@IOSVC@@`：各服务 cgroup 累计字节；
/// - `@@IOEND@@`：脚本跑完标记（缺它说明脚本被超时截断，整次采样作废）。
///
/// 口径说明：
/// - `io:v2` / `io:v1` 标记 cgroup 版本：**以 `/sys/fs/cgroup/cgroup.controllers`
///   是否存在判定**（cgroup v2 统一层级的标志），不能用 `system.slice` 目录
///   是否存在——容器内 cgroup namespace 隔离后看不到它，非 systemd 发行版
///   也没有，会把「v2 但没有 systemd 层级」误判成 v1；
/// - `io:units:yes|no` 标记服务层级是否可用：v2 看 `system.slice`（systemd
///   单元与容器 scope 都在这层），v1 看 `blkio` 目录（blkio 控制器）；
/// - 每个 `io:<path>` 标记其后的计数行归属哪个 cgroup
///   （`${f%/<文件名>}` 先剥掉文件名，marker 里是干净的 cgroup 目录路径，
///   否则跨轮做差值的主键会带上文件名）；
/// - v2 扫 `system.slice` 与 `user.slice`（用户级服务/rootless podman），
///   读 `io.stat`（`rbytes=`/`wbytes=`）；
/// - v1（CentOS 7 / RHEL 7 等，内核 3.x）扫 `blkio` 下的服务目录，读
///   `blkio.io_service_bytes`，脚本侧用 awk 归一成同样的 `rbytes=`/`wbytes=`
///   格式，解析端只需认一种行格式；
/// - **v1 的两个坑（真机 CentOS 7.9 / 内核 3.10 实测）**：
///   ① 该文件是 `Total <字节>` 单列格式（读写不可拆分），不是 `maj:min Read/Write`
///   ——awk 要认这两种格式，只有 `Total` 时读写各算一半并在界面上标注口径；
///   ② `blkio/docker/`、`blkio/system.slice/`、`blkio/user.slice/`、
///   `blkio/machine.slice/` 都是**聚合层**（汇总其下所有子 cgroup），扫到会与
///   子服务重复计数——脚本按目录名跳过，只取叶子服务目录；
///   ③ blkio 计数可能**全为 0**（该机未启用 blkio 统计），此时 blkio 段没有有效
///   数据，自动落到进程级兜底。
/// - `[ -r ]` 兜住无权限/不存在的目录，busybox 的 sh 同样可跑。
pub(crate) const IO_SCRIPT: &str = concat!(
    // ---- 整机设备累计扇区 ----
    "echo @@IO@@\n",
    "cat /proc/diskstats 2>/dev/null\n",
    "echo @@IOSVC@@\n",
    // ---- 分支：cgroup v2（统一层级）----
    "if [ -f /sys/fs/cgroup/cgroup.controllers ]; then\n",
    "  echo io:v2\n",
    "  if [ -d /sys/fs/cgroup/system.slice ]; then echo io:units:yes; else echo io:units:no; fi\n",
    "  for base in /sys/fs/cgroup/system.slice /sys/fs/cgroup/user.slice; do\n",
    "    for f in \"$base\"/*/io.stat; do\n",
    "      [ -r \"$f\" ] || continue\n",
    "      d=${f%/io.stat}\n",
    "      echo \"io:${d#/sys/fs/cgroup}\"\n",
    "      cat \"$f\"\n",
    "    done\n",
    "  done\n",
    // ---- 分支：cgroup v1（CentOS 7 等，内核 3.x）----
    "else\n",
    "  echo io:v1\n",
    "  nz=0\n",
    "  if [ -d /sys/fs/cgroup/blkio ]; then\n",
    "    echo io:units:yes\n",
    // 单次 awk 处理全部叶子服务目录：文件清单由 shell 喂给 awk，awk 自己 open/read，
    // 全程只有 1 个 awk 进程（原实现每个文件 fork 一次，4.2 实测 460 个文件 ≈ 0.75s）
    "    blk=$(for f in /sys/fs/cgroup/blkio/*/*/blkio.io_service_bytes; do\n",
    "      [ -r \"$f\" ] && printf '%s\\n' \"$f\"\n",
    "    done | awk '{\n",
    "      f = $0\n",
    "      p = f\n",
    "      sub(/\\/blkio\\.io_service_bytes$/, \"\", p)\n",
    "      sub(/^\\/sys\\/fs\\/cgroup\\/blkio/, \"\", p)\n",
    "      t = 0; lg = 0\n",
    "      while ((getline line < f) > 0) {\n",
    "        n = split(line, F)\n",
    "        if (n < 2) continue\n",
    // CentOS 7 的该文件是 `Total <字节>` 单列格式（读写不可拆分）；新内核是
    // `<maj:min> Read/Write <字节>`。两种都认，只有 Total 时读写各算一半
    "        if (F[2] == \"Read\") continue\n",
    "        if (F[2] == \"Write\") continue\n",
    "        if (F[2] == \"Total\") { t += F[3]; continue }\n",
    "        if (F[1] == \"Total\") { t += F[2]; continue }\n",
    "        if (F[2] ~ /^[0-9]+$/) lg += F[2]\n",
    "      }\n",
    "      close(f)\n",
    // 无论哪种格式都带上 total= 标记：调用方据此判断「该 cgroup 有没有实际 IO」
    //（CentOS 7 上 blkio 统计未启用时全是 0，要转进程级兜底）
    "      if (t > 0) { out[++m] = sprintf(\"io:%s\\nrbytes=%d wbytes=%d total=%d\", p, int(t/2), int(t/2), t); s += t }\n",
    "      else if (lg > 0) { out[++m] = sprintf(\"io:%s\\nrbytes=0 wbytes=0 total=%d legacy=1\", p, lg); lz += lg }\n",
    "      else { out[++m] = sprintf(\"io:%s\\nrbytes=0 wbytes=0 total=0\", p) }\n",
    "    }\n",
    "    END {\n",
    // 全部计数为 0（该机未启用 blkio 统计）→ 不输出几百个空服务，
    // 只留一个标记让调用方转进程级兜底
    "      if (s > 0 || lz > 0) { for (i = 1; i <= m; i++) print out[i] } else print \"io:blkio:zero\"\n",
    "    }')\n",
    "    case \"$blk\" in\n",
    "      *\"io:blkio:zero\"*) ;;\n",
    "      *) nz=1 ;;\n",
    "    esac\n",
    "    printf '%s\\n' \"$blk\"\n",
    "  else\n",
    "    echo io:units:no\n",
    "  fi\n",
    // ---- 进程级兜底：blkio 没产出服务、或计数全为 0（未启用）----
    "  if [ \"$nz\" -eq 0 ]; then\n",
    "    echo @@IOPROC@@\n",
    // 一次 awk 处理全部进程：pid 清单由 shell 喂进来，awk 自己 open/read
    // /proc/<pid>/io 与 /proc/<pid>/cgroup（原实现逐进程 fork，4.2 实测 1729 个 ≈ 0.8s）
    //
    // **按 cgroup 路径在远端聚合**：同一服务有多个进程时先在 awk 里加总，
    // 输出从「每进程一行」（4.2 上 1248 行 ≈ 90KB）缩到「每服务一行」
    // （≈ 155 行 ≈ 12KB）。慢链路上（实测 4.2 只有 ~1KB/s）这 8 倍差距
    // 决定了 IO 区块能不能传得完。解析端本来就按路径累加，结果完全一致。
    "    for p in /proc/[0-9]*; do printf '%s\\n' \"${p#/proc/}\"; done | awk '{\n",
    "      pid = $0\n",
    "      rb = \"\"; wb = \"\"; sp = \"\"; sn = \"\"\n",
    "      while ((getline line < (\"/proc/\" pid \"/io\")) > 0) {\n",
    "        if (line ~ /^read_bytes:/) { rb = line; sub(/^read_bytes:[ \\t]*/, \"\", rb) }\n",
    "        else if (line ~ /^write_bytes:/) { wb = line; sub(/^write_bytes:[ \\t]*/, \"\", wb) }\n",
    "      }\n",
    "      close(\"/proc/\" pid \"/io\")\n",
    "      if (rb == \"\") next\n",
    // 服务路径：优先 blkio 行的 cgroup 路径；它是 / 时（进程在根 cgroup）退回
    // name=systemd: 行的 systemd 层级路径
    "      while ((getline line < (\"/proc/\" pid \"/cgroup\")) > 0) {\n",
    "        i = index(line, \":\")\n",
    "        if (i == 0) continue\n",
    "        rest = substr(line, i + 1)\n",
    "        j = index(rest, \":\")\n",
    "        if (j == 0) continue\n",
    "        ctrl = substr(rest, 1, j - 1)\n",
    "        cpath = substr(rest, j + 1)\n",
    "        if (ctrl ~ /blkio/) { if (cpath != \"/\") sp = cpath }\n",
    "        else if (ctrl == \"name=systemd\") sn = cpath\n",
    "      }\n",
    "      close(\"/proc/\" pid \"/cgroup\")\n",
    "      if (sp == \"\") sp = sn\n",
    "      if (sp == \"\" || sp == \"/\") next\n",
    // 按服务路径加总（远端聚合，避免每进程一行把慢链路撑爆）
    "      sumr[sp] += rb + 0\n",
    "      sumw[sp] += (wb == \"\" ? 0 : wb + 0)\n",
    "      n++\n",
    "    }\n",
    "    END {\n",
    "      for (p in sumr) printf \"iop:%s %d %d\\n\", p, sumr[p], sumw[p]\n",
    "      print \"io:procn:\" n\n",
    "    }\n",
    "    '\n",
    "  fi\n",
    "fi\n",
    // 脚本跑完标记：缺它说明被超时截断，整次采样作废
    "echo @@IOEND@@\n",
);

/// 单个整块设备的累计读写字节
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DevCounters {
    pub name: String,
    pub read: u64,
    pub write: u64,
}

/// 单个服务 cgroup 的累计读写字节
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SvcCounters {
    /// cgroup 路径（`/system.slice/nginx.service`），跨轮做差值的主键
    pub path: String,
    pub read: u64,
    pub write: u64,
}

/// 一轮磁盘 IO 原始快照（累计值，尚未做差）
#[derive(Debug, Clone, Default)]
pub(crate) struct IoRaw {
    pub devs: Vec<DevCounters>,
    pub services: Vec<SvcCounters>,
    /// 主机能否按服务统计（cgroup v2 且能读到 io.stat）
    pub services_supported: bool,
    /// 不能按服务统计的原因（供界面直接说明，不让用户猜）
    pub unsupported_reason: Option<&'static str>,
    /// 服务级数据来源：`v2` / `v1`（blkio）/ `proc`（进程级兜底）
    pub services_source: &'static str,
}

/// 单个服务的速率（bytes/s）
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct IoServicePayload {
    /// 服务名：systemd 单元名（含 `.service`）或容器名（查不到名称时 12 位短 ID）
    pub name: String,
    /// `svc` = systemd 单元；`ctr` = 容器 scope
    pub kind: &'static str,
    pub read: f64,
    pub write: f64,
}

/// 磁盘 IO 区块（0x06 帧 `io` 字段）
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct IoPayload {
    /// 整机读速率 bytes/s（所有整块物理盘之和）
    pub read_rate: f64,
    /// 整机写速率 bytes/s
    pub write_rate: f64,
    /// 按服务读写的速率榜（合计降序，最多 [`TOP_IO_SERVICES`] 条）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<IoServicePayload>,
    /// 全量服务列表：仅磁盘 IO 弹窗订阅期间下发（常态为空、不占带宽）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<IoServicePayload>,
    /// 主机能否按服务统计；false 时前端只显示整机速率并注明原因
    pub services_supported: bool,
    /// 不能按服务统计的具体原因（supported 为 true 时为空串，前端直接显示）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub unsupported_reason: String,
    /// 服务级数据来源：`v2` = cgroup v2 io.stat，`v1` = cgroup v1 blkio，
    /// `proc` = 进程级兜底（v1 且 blkio 不可读时，只能覆盖当前用户可见的进程）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub services_source: String,
}

fn is_num(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// 是否是「整块物理盘」的设备名。
/// 分区（`sda1`/`nvme0n1p1`/`mmcblk0p1`）与伪设备（`loop*`/`ram*`/`zram*`）返回
/// false：前者会与整盘重复计数，后者不是真实磁盘 IO。
fn is_whole_disk(name: &str) -> bool {
    let letters = |p: &str| {
        name.strip_prefix(p)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase()))
    };
    if letters("sd") || letters("hd") || letters("vd") || letters("xvd") {
        return true;
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        return rest
            .split_once('n')
            .is_some_and(|(a, b)| is_num(a) && is_num(b));
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return is_num(rest);
    }
    false
}

/// 解析 `/proc/diskstats`：只取整块盘的 `sectors read` / `sectors written`。
///
/// 列序（`major minor name` 之后）：reads, reads_merged, **sectors_read**,
/// ms_reading, writes, writes_merged, **sectors_written** …
/// 行不足 7 列（老内核/异常输出）整行丢弃。
pub(crate) fn parse_diskstats(text: &str) -> Vec<DevCounters> {
    let mut out: Vec<DevCounters> = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(_major), Some(_minor), Some(name)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if !is_whole_disk(name) {
            continue;
        }
        let fields: Vec<u64> = it.map(|t| t.parse().unwrap_or(0)).collect();
        if fields.len() < 7 {
            continue;
        }
        if out.iter().any(|d| d.name == name) {
            continue;
        }
        out.push(DevCounters {
            name: name.to_string(),
            read: fields[2].saturating_mul(SECTOR_BYTES),
            write: fields[6].saturating_mul(SECTOR_BYTES),
        });
    }
    out
}

/// 解析 `@@IOSVC@@` 段：`io:v2|v1` 标记 + 每个 cgroup 的 `io.stat` 行。
///
/// `io.stat` 形如 `8:0 rbytes=… wbytes=… rios=… wios=…`，同一 cgroup 可能有多块设备，
/// 按路径累加。
///
/// 返回 `(能否按服务统计, 服务列表, 不能的原因, 数据来源)`。三种降级要分清，
/// 否则界面只能说一句「不支持」，用户无从判断是主机不支持还是采集没成功：
/// - 非 cgroup v2（`cgroup.controllers` 不存在）→ 主机用 cgroup v1，读 blkio；
/// - 是 v2 但没有 systemd 服务层级（`system.slice` 不存在）→ 容器内 namespace
///   隔离或非 systemd 发行版，服务级统计无从谈起；
/// - 是 v2 有 systemd 层级却一个 `io.stat` 都读不到 → io 控制器没在
///   `cgroup.subtree_control` 里委派，采集本身失败。
pub(crate) fn parse_io_services(
    text: &str,
) -> (bool, Vec<SvcCounters>, Option<&'static str>, &'static str) {
    // 版本标记只用来挑降级文案；「能不能按服务统计」最终由「读到服务数据」决定
    let mut is_v2 = false;
    let mut has_units = false;
    let mut cur: Option<String> = None;
    let mut acc: HashMap<String, (u64, u64)> = HashMap::new();
    // 进程级兜底段（@@IOPROC@@）：`iop:<cgroup路径> <read_bytes> <write_bytes>`
    // 同一服务有多个进程时按路径累加
    let mut proc_acc: HashMap<String, (u64, u64)> = HashMap::new();
    let mut proc_count = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        // 进程级兜底行：`iop:/system.slice/nginx.service 12345 6789`
        if let Some(rest) = trimmed.strip_prefix("iop:") {
            let mut it = rest.split_whitespace();
            let Some(path) = it.next() else { continue };
            let r: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let w: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let e = proc_acc.entry(path.to_string()).or_insert((0, 0));
            e.0 = e.0.saturating_add(r);
            e.1 = e.1.saturating_add(w);
            proc_count += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("io:") {
            match rest.trim() {
                "v2" => {
                    is_v2 = true;
                    cur = None;
                }
                "v1" => {
                    is_v2 = false;
                    cur = None;
                }
                "units:yes" => {
                    has_units = true;
                    cur = None;
                }
                "units:no" => {
                    has_units = false;
                    cur = None;
                }
                // blkio 计数全为 0 的标记（脚本侧省掉几百个空服务行）：
                // 本段没有服务可解析，后面会落到进程级兜底
                "blkio:zero" => {
                    cur = None;
                }
                path if path.starts_with('/') => {
                    cur = Some(path.to_string());
                    acc.entry(path.to_string()).or_insert((0, 0));
                }
                _ => cur = None,
            }
            continue;
        }
        let Some(path) = cur.as_ref() else {
            continue;
        };
        let mut read = 0u64;
        let mut write = 0u64;
        let mut legacy = false;
        // v1 的 `Total` 单列格式：读写不可拆分，脚本按各半归一
        let mut split = false;
        for kv in trimmed.split_whitespace() {
            if let Some(v) = kv.strip_prefix("rbytes=") {
                read = v.parse().unwrap_or(0);
            } else if let Some(v) = kv.strip_prefix("wbytes=") {
                write = v.parse().unwrap_or(0);
            } else if kv.starts_with("total=") {
                split = true;
            } else if kv.starts_with("legacy=") {
                // 老内核的 blkio.io_service_bytes 只有读写合计、不可拆分：
                // 宁可跳过这个服务，也不能把合计当成读速率报出去
                legacy = true;
            }
        }
        let _ = split;
        if legacy {
            acc.remove(path);
            continue;
        }
        if let Some(entry) = acc.get_mut(path) {
            entry.0 = entry.0.saturating_add(read);
            entry.1 = entry.1.saturating_add(write);
        }
    }
    let mut services: Vec<SvcCounters> = acc
        .into_iter()
        .map(|(path, (read, write))| SvcCounters { path, read, write })
        .collect();
    // 路径排序：同一份输入多次解析结果稳定，便于单测与跨轮差值调试
    services.sort_by(|a, b| a.path.cmp(&b.path));

    // blkio 段没产出**有效**服务时，用进程级兜底段（v1 且 blkio 不可读/未启用时）
    //
    // 「计数全 0」也算无效：CentOS 7 上 blkio 统计默认不启用
    // （`blkio.io_service_bytes` 每行都是 `Total 0`），此时 blkio 段能列出服务名
    // 却全是 0——比「不支持」更容易误导人（看着像服务真没在读写）。
    let blkio_usable = !services.is_empty()
        && services
            .iter()
            .any(|s| s.read > 0 || s.write > 0);
    let mut source = if is_v2 { "v2" } else { "v1" };
    if !blkio_usable && !proc_acc.is_empty() {
        services = proc_acc
            .into_iter()
            .map(|(path, (read, write))| SvcCounters { path, read, write })
            .collect();
        services.sort_by(|a, b| a.path.cmp(&b.path));
        source = "proc";
    }
    let _ = proc_count;

    // 三种降级分清：v1 无 blkio / v2 无 systemd 层级 / io 控制器未启用
    let reason = if !has_units {
        Some(if is_v2 {
            "该主机无 systemd 服务层级（容器或非 systemd 系统）"
        } else {
            "该主机使用 cgroup v1，未启用 blkio 控制器"
        })
    } else if services.is_empty() {
        Some(if is_v2 {
            "该主机 cgroup 未启用 io 控制器"
        } else {
            "该主机 cgroup v1 的 blkio 无可读数据"
        })
    } else {
        None
    };
    // 只有真的拿到服务数据才算「支持按服务统计」
    let supported = reason.is_none();
    (supported, services, reason, source)
}

/// 解析独立 IO 采集脚本（[`IO_SCRIPT`]）的输出。
///
/// 与主采集脚本的解析是分开的：IO 现在跑在自己的 exec 通道上，输出自成一套
/// （`@@IO@@` 整机 diskstats / `@@IOSVC@@` 服务级 / `@@IOPROC@@` 进程级兜底 /
/// `@@IOEND@@` 跑完标记）。
///
/// 缺 `@@IOEND@@` 说明脚本被超时截断 → 返回 `None`：半截输出算出来的速率是错的，
/// 宁可这一轮没有 IO 数据，也不要把错值推给界面。
pub(crate) fn parse_io_script_output(text: &str) -> Option<IoRaw> {
    let mut dev_lines = String::new();
    let mut svc_lines = String::new();
    let mut section = "";
    let mut ended = false;
    for line in text.lines() {
        match line.trim() {
            "@@IO@@" => {
                section = "dev";
                continue;
            }
            // 服务段与进程级兜底段格式不同，但都由 parse_io_services 认：
            // 前者 `io:<路径>` + 计数行，后者 `iop:<路径> <读> <写>`
            "@@IOSVC@@" | "@@IOPROC@@" => {
                section = "svc";
                continue;
            }
            "@@IOEND@@" => {
                ended = true;
                section = "";
                continue;
            }
            _ => {}
        }
        match section {
            "dev" => {
                dev_lines.push_str(line);
                dev_lines.push('\n');
            }
            "svc" => {
                svc_lines.push_str(line);
                svc_lines.push('\n');
            }
            _ => {}
        }
    }
    if !ended {
        return None;
    }
    let (services_supported, services, unsupported_reason, services_source) =
        parse_io_services(&svc_lines);
    Some(IoRaw {
        devs: parse_diskstats(&dev_lines),
        services,
        services_supported,
        unsupported_reason,
        services_source,
    })
}

/// 区间速率：累计值回退（容器重建/cgroup 重建）与非法间隔都返回 0，不出负值
pub(crate) fn io_rate(prev: u64, cur: u64, secs: f64) -> f64 {
    if secs <= f64::EPSILON {
        return 0.0;
    }
    cur.saturating_sub(prev) as f64 / secs
}

/// 从 cgroup 路径提取容器 ID（已转小写）；不是容器路径返回 None。
///
/// 容器 scope 形如 `docker-<64hex>.scope`、`cri-containerd-<id>.scope`、
/// `libpod-<id>.scope`（podman）；cgroup v1（CentOS 7 等）的容器目录是
/// 纯 64 位 hex（`/docker/<id>`），没有 `docker-` 前缀也没有 `.scope` 后缀
/// ——按「纯 hex 就当容器 id」识别，否则会被当成 systemd 单元显示成裸 id。
fn container_id_from_path(path: &str) -> Option<String> {
    let last = path.rsplit('/').next().unwrap_or(path);
    if let Some(stem) = last.strip_suffix(".scope").and_then(|s| {
        ["docker-", "cri-containerd-", "libpod-", "containerd-"]
            .iter()
            .find_map(|p| s.strip_prefix(p))
    }) {
        let id = stem.trim();
        if !id.is_empty() {
            return Some(id.to_ascii_lowercase());
        }
    }
    // v1 的容器目录：纯 hex（12~64 位）
    if last.len() >= 12
        && last.len() <= 64
        && last.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Some(last.to_ascii_lowercase());
    }
    None
}

/// cgroup 路径 →（展示名, 类别）。
/// 容器路径：名称能从 docker 名称缓存里查到就用容器名，查不到退 12 位短 ID
/// （与 `docker ps` 的短 ID 一致）；其余按 systemd 单元原名显示。
fn service_label(path: &str, names: &HashMap<String, String>) -> (String, &'static str) {
    if let Some(id) = container_id_from_path(path) {
        let name = container_name_for(names, &id)
            .map(str::to_string)
            .unwrap_or_else(|| id.chars().take(12).collect());
        return (name, "ctr");
    }
    let last = path.rsplit('/').next().unwrap_or(path);
    (last.to_string(), "svc")
}

/// 服务列表里是否还有「是容器但名称缓存查不到」的条目。
///
/// collector 据此决定要不要单独补查一次容器名：慢链路（4.2 实测）上主采集
/// 脚本会被超时截断，排在进程段之后的 `@@DOCKERNAMES@@` 段永远传不到，
/// `docker_names` 一直为空，IO 榜只能退回显示 12 位短 ID。
pub(crate) fn has_unresolved_containers(raw: &IoRaw, names: &HashMap<String, String>) -> bool {
    raw.services.iter().any(|s| {
        container_id_from_path(&s.path).is_some_and(|id| container_name_for(names, &id).is_none())
    })
}

/// 用本轮快照与上一轮快照算速率并组 payload。
///
/// 无上一轮（首帧）时速率全 0，与 CPU/网络「首帧无差值」口径一致；服务榜按
/// 合计降序截断到 [`TOP_IO_SERVICES`]，排序键稳定（合计 → 读 → 名称），
/// 相同速率时不会每帧抖动。
///
/// `full` 为真时**额外**下发全量服务列表 `all`（磁盘 IO 弹窗打开期间订阅用，
/// 沿用进程全量列表的按需下发模式）。
///
/// 注意：全量与截断榜单**同时**下发，榜单不清空——弹窗开着的时候侧栏仍要看
/// 得见「谁在读写」；早前把榜单挪进 `all` 的做法会让侧栏在弹窗打开期间变成
/// 「当前无服务读写」，全量开关一旦卡住（关闭时序问题）侧栏就一直空着。
pub(crate) fn build_io_payload(
    cur: &IoRaw,
    prev: Option<&(Instant, IoRaw)>,
    now: Instant,
    docker_names: &HashMap<String, String>,
    full: bool,
) -> IoPayload {
    let secs = prev
        .map(|(at, _)| now.saturating_duration_since(*at).as_secs_f64())
        .unwrap_or(0.0);

    let mut read_rate = 0.0;
    let mut write_rate = 0.0;
    if let Some((_, prev_raw)) = prev {
        let prev_devs: HashMap<&str, &DevCounters> =
            prev_raw.devs.iter().map(|d| (d.name.as_str(), d)).collect();
        for d in &cur.devs {
            if let Some(old) = prev_devs.get(d.name.as_str()) {
                read_rate += io_rate(old.read, d.read, secs);
                write_rate += io_rate(old.write, d.write, secs);
            }
        }
    }

    let mut services: Vec<IoServicePayload> = Vec::new();
    if cur.services_supported {
        let prev_svcs: HashMap<&str, &SvcCounters> = prev
            .map(|(_, raw)| raw.services.iter().map(|s| (s.path.as_str(), s)).collect())
            .unwrap_or_default();
        for s in &cur.services {
            let (read, write) = match prev_svcs.get(s.path.as_str()) {
                Some(old) => (io_rate(old.read, s.read, secs), io_rate(old.write, s.write, secs)),
                None => (0.0, 0.0),
            };
            let (name, kind) = service_label(&s.path, docker_names);
            services.push(IoServicePayload {
                name,
                kind,
                read,
                write,
            });
        }
    }
    services.sort_by(|a, b| {
        let ta = a.read + a.write;
        let tb = b.read + b.write;
        tb.partial_cmp(&ta)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.read.partial_cmp(&a.read).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.name.cmp(&b.name))
    });

    // 弹窗订阅期间额外下发全量：榜单照常保留（侧栏要看），all 带全部服务
    // （前端弹窗读 all）。全量只在弹窗打开期间出现，帧体积按需增长。
    let all = if full {
        services.clone()
    } else {
        Vec::new()
    };
    services.truncate(TOP_IO_SERVICES);

    IoPayload {
        read_rate,
        write_rate,
        services,
        all,
        services_supported: cur.services_supported,
        unsupported_reason: cur.unsupported_reason.unwrap_or("").to_string(),
        services_source: cur.services_source.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const DISKSTATS: &str = "\
   8       0 sda 1000 0 2000 50 500 0 4000 60 0 0 0
   8       1 sda1 900 0 1800 45 400 0 3200 50 0 0 0
 259       0 nvme0n1 10 0 100 1 20 0 200 2 0 0 0
 259       1 nvme0n1p1 10 0 100 1 20 0 200 2 0 0 0
 253       0 dm-0 30 0 300 3 40 0 400 4 0 0 0
   7       0 loop0 1 0 8 0 0 0 0 0 0 0 0
   1       0 ram0 0 0 0 0 0 0 0 0 0 0 0
 179       0 mmcblk0 5 0 50 0 6 0 60 0 0 0 0
 179       1 mmcblk0p1 5 0 50 0 6 0 60 0 0 0 0
";

    #[test]
    fn diskstats_real_kernel_6_18_lines() {
        // 取自 Ubuntu（WSL2, 6.18）真实输出：name 之后 17+ 列，
        // sectors_read 在第 3 列、sectors_written 在第 7 列（0 基下标 2/6）
        let text = "\
   8       0 sda 713 441 317842 258 0 0 0 0 0 228 258 0 0 0 0 0 0
   8      48 sdd 8179 5160 1363210 6632 1215 648 20256 2893 1 1616 9683 57 10 56752 13 202 144
";
        let devs = parse_diskstats(text);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].read, 317_842 * SECTOR_BYTES);
        assert_eq!(devs[0].write, 0);
        assert_eq!(devs[1].read, 1_363_210 * SECTOR_BYTES);
        assert_eq!(devs[1].write, 20_256 * SECTOR_BYTES);
    }

    #[test]
    fn io_services_real_cgroup_v2_lines() {
        // 真实 system.slice：systemd 单元与 docker scope 都是同一层的 io.stat。
        // marker 是 cgroup 目录路径（脚本已剥掉 `/io.stat`）
        let text = "\
io:v2
io:units:yes
io:/system.slice/chrony.service
8:48 rbytes=5926912 wbytes=0 rios=38 wios=0 dbytes=0 dios=0
io:/system.slice/docker-c14344ab07ed960f4155b5dbf42886177c79f983dd8f90404104b12ff93f37d1.scope
8:48 rbytes=59793408 wbytes=114688 rios=831 wios=38 dbytes=0 dios=0
";
        let (supported, svcs, reason, _src) = parse_io_services(text);
        assert!(supported);
        assert!(reason.is_none());
        assert_eq!(svcs.len(), 2);
        let chrony = svcs
            .iter()
            .find(|s| s.path.ends_with("chrony.service"))
            .expect("chrony");
        assert_eq!(chrony.read, 5_926_912);
        assert_eq!(chrony.write, 0);
        let names = HashMap::new();
        let ctr = svcs
            .iter()
            .find(|s| s.path.contains("docker-"))
            .expect("docker scope");
        let (name, kind) = service_label(&ctr.path, &names);
        assert_eq!(kind, "ctr");
        assert_eq!(name, "c14344ab07ed");
    }

    #[test]
    fn diskstats_keeps_whole_disks_only() {
        let devs = parse_diskstats(DISKSTATS);
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["sda", "nvme0n1", "mmcblk0"]);
    }

    #[test]
    fn diskstats_sectors_to_bytes() {
        let devs = parse_diskstats(DISKSTATS);
        let sda = &devs[0];
        assert_eq!(sda.read, 2000 * SECTOR_BYTES);
        assert_eq!(sda.write, 4000 * SECTOR_BYTES);
    }

    #[test]
    fn diskstats_truncated_line_dropped() {
        // 只有 6 列（缺 sectors_written）整行丢弃，不报半个设备
        assert!(parse_diskstats("8 0 sda 1 0 2 0 3\n").is_empty());
        assert!(parse_diskstats("").is_empty());
        assert!(parse_diskstats("garbage\n").is_empty());
    }

    #[test]
    fn io_services_marks_v2_and_sums_devices() {
        let text = "\
io:v2
io:units:yes
io:/system.slice/nginx.service
8:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0
8:32 rbytes=50 wbytes=25 rios=1 wios=1 dbytes=0 dios=0
io:/system.slice/docker-abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789.scope
8:0 rbytes=7 wbytes=8 rios=1 wios=1 dbytes=0 dios=0
";
        let (supported, svcs, reason, _src) = parse_io_services(text);
        assert!(supported);
        assert!(reason.is_none());
        assert_eq!(svcs.len(), 2);
        // 路径升序：docker- 前缀排在 nginx 之前
        assert!(svcs[0].path.contains("docker-"));
        let nginx = svcs
            .iter()
            .find(|s| s.path.ends_with("nginx.service"))
            .expect("nginx");
        assert_eq!(nginx.read, 150);
        assert_eq!(nginx.write, 225);
    }

    #[test]
    fn io_services_v1_unsupported() {
        let (supported, svcs, reason, _src) = parse_io_services("io:v1\n");
        assert!(!supported);
        assert!(svcs.is_empty());
        // 原因要具体：不能只说「不支持」，用户得知道是 cgroup 版本问题
        assert!(reason.unwrap().contains("cgroup v1"));
    }

    #[test]
    fn io_services_cgroup_v1_blkio_supported() {
        // CentOS 7 / RHEL 7（内核 3.x）：cgroup v1，但有 blkio 控制器，
        // 脚本把 blkio.io_service_bytes 归一成 rbytes=/wbytes=
        let text = "\
io:v1
io:units:yes
io:/system.slice/nginx.service
rbytes=12345 wbytes=6789
io:/docker/abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789
rbytes=7 wbytes=8
";
        let (supported, svcs, reason, _src) = parse_io_services(text);
        assert!(supported, "v1 + blkio 也应支持，原因：{reason:?}");
        assert!(reason.is_none());
        assert_eq!(svcs.len(), 2);
        let nginx = svcs
            .iter()
            .find(|s| s.path.ends_with("nginx.service"))
            .expect("nginx");
        assert_eq!(nginx.read, 12345);
        assert_eq!(nginx.write, 6789);
        // v1 的容器目录是纯 hex：应识别成容器并查到名称
        let mut names = HashMap::new();
        names.insert(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_string(),
            "my-app".to_string(),
        );
        let ctr = svcs
            .iter()
            .find(|s| s.path.starts_with("/docker/"))
            .expect("docker dir");
        let (name, kind) = service_label(&ctr.path, &names);
        assert_eq!(kind, "ctr");
        assert_eq!(name, "my-app");
    }

    #[test]
    fn io_services_cgroup_v1_legacy_format_skipped() {
        // 老内核的 blkio.io_service_bytes 只有读写合计、不可拆分 → 跳过该服务，
        // 宁可少列也不能把合计当成读速率
        let text = "\
io:v1
io:units:yes
io:/system.slice/old.service
rbytes=0 wbytes=0 legacy=19134
io:/system.slice/new.service
rbytes=100 wbytes=200
";
        let (supported, svcs, reason, _src) = parse_io_services(text);
        assert!(supported);
        assert!(reason.is_none());
        assert_eq!(svcs.len(), 1);
        assert!(svcs[0].path.ends_with("new.service"));
    }

    #[test]
    fn io_services_cgroup_v1_without_blkio() {
        // v1 但没挂 blkio 控制器 → 不支持
        let (supported, svcs, reason, _src) = parse_io_services("io:v1\nio:units:no\n");
        assert!(!supported);
        assert!(svcs.is_empty());
        assert!(reason.unwrap().contains("blkio"));
    }

    #[test]
    fn io_services_v2_without_systemd_slice() {
        // 容器内 cgroup namespace 隔离 / 非 systemd 发行版：v2 但没有服务层级
        let (supported, svcs, reason, _src) = parse_io_services("io:v2\nio:units:no\n");
        assert!(!supported);
        assert!(svcs.is_empty());
        assert!(reason.unwrap().contains("systemd"));
    }

    #[test]
    fn io_services_v2_without_io_controller() {
        // 有 systemd 层级但 io 控制器没委派：一个 io.stat 都读不到
        let (supported, svcs, reason, _src) = parse_io_services("io:v2\nio:units:yes\n");
        assert!(!supported);
        assert!(svcs.is_empty());
        assert!(reason.unwrap().contains("io 控制器"));
    }

    #[test]
    fn io_services_empty_output() {
        let (supported, svcs, reason, _src) = parse_io_services("");
        assert!(!supported);
        assert!(svcs.is_empty());
        assert!(reason.is_some());
    }

    #[test]
    fn io_services_proc_fallback_used_when_blkio_unavailable() {
        // v1 且 blkio 段没产出服务 → 用进程级兜底段（@@IOPROC@@）：
        // 格式 `iop:<cgroup路径> <read_bytes> <write_bytes>`，同一服务多进程要累加
        let text = "\
io:v1
io:units:yes
iop:/system.slice/nginx.service 1000 200
iop:/system.slice/nginx.service 500 100
iop:/system.slice/postgresql.service 7000 300
io:procn:3
";
        let (supported, svcs, reason, source) = parse_io_services(text);
        assert!(supported, "进程级兜底也应支持，原因：{reason:?}");
        assert!(reason.is_none());
        assert_eq!(source, "proc");
        assert_eq!(svcs.len(), 2);
        let nginx = svcs
            .iter()
            .find(|s| s.path.ends_with("nginx.service"))
            .expect("nginx");
        // 两个进程要累加
        assert_eq!(nginx.read, 1500);
        assert_eq!(nginx.write, 300);
        let pg = svcs
            .iter()
            .find(|s| s.path.ends_with("postgresql.service"))
            .expect("pg");
        assert_eq!(pg.read, 7000);
        assert_eq!(pg.write, 300);
    }

    #[test]
    fn io_services_proc_fallback_not_used_when_blkio_has_data() {
        // blkio 有数据时优先用它，进程级段不参与（否则会重复计数）
        let text = "\
io:v1
io:units:yes
io:/system.slice/nginx.service
rbytes=12345 wbytes=6789
iop:/system.slice/nginx.service 1000 200
";
        let (supported, svcs, reason, source) = parse_io_services(text);
        assert!(supported);
        assert!(reason.is_none());
        assert_eq!(source, "v1");
        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].read, 12345);
    }

    #[test]
    fn io_services_cgroup_v1_total_format() {
        // CentOS 7 真机格式：blkio.io_service_bytes 是 `Total <字节>` 单列，
        // 读写不可拆分，脚本归一成读写各半 + total= 标记
        let text = "\
io:v1
io:units:yes
io:/system.slice/nginx.service
rbytes=6176 wbytes=6176 total=12352
io:/system.slice/postgresql.service
rbytes=0 wbytes=0 total=0
";
        let (supported, svcs, reason, source) = parse_io_services(text);
        assert!(supported, "原因：{reason:?}");
        assert!(reason.is_none());
        assert_eq!(source, "v1");
        assert_eq!(svcs.len(), 2);
        let nginx = svcs
            .iter()
            .find(|s| s.path.ends_with("nginx.service"))
            .expect("nginx");
        assert_eq!(nginx.read, 6176);
        assert_eq!(nginx.write, 6176);
    }

    #[test]
    fn io_services_proc_fallback_used_when_blkio_all_zero() {
        // blkio 段列出了服务但计数全为 0（CentOS 7 上 blkio 统计未启用）→
        // 必须转进程级兜底，而不是显示一屏 0（看着像服务真没在读写）
        let text = "\
io:v1
io:units:yes
io:/system.slice/nginx.service
rbytes=0 wbytes=0 total=0
io:/system.slice/postgresql.service
rbytes=0 wbytes=0 total=0
iop:/system.slice/nginx.service 4096 8192
";
        let (supported, svcs, reason, source) = parse_io_services(text);
        assert!(supported, "原因：{reason:?}");
        assert!(reason.is_none());
        assert_eq!(source, "proc");
        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].path, "/system.slice/nginx.service");
        assert_eq!(svcs[0].read, 4096);
    }

    #[test]
    fn io_rate_handles_reset_and_zero_interval() {
        assert_eq!(io_rate(100, 300, 2.0), 100.0);
        // 计数器回退（容器重建）不出负速率
        assert_eq!(io_rate(500, 100, 2.0), 0.0);
        assert_eq!(io_rate(100, 300, 0.0), 0.0);
    }

    #[test]
    fn service_label_container_and_service() {
        // 名称缓存的键是 `docker ps --no-trunc` 的全 ID，cgroup 侧可能只拿到前 12~64 位，
        // container_name_for 以前缀匹配兜住这种截断
        let full = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let mut names = HashMap::new();
        names.insert(full.to_string(), "my-app".to_string());
        let (name, kind) = service_label(&format!("/system.slice/docker-{full}.scope"), &names);
        assert_eq!((name.as_str(), kind), ("my-app", "ctr"));

        // 名称查不到：退 12 位短 ID
        let (name, kind) = service_label(
            "/system.slice/docker-ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff.scope",
            &names,
        );
        assert_eq!(kind, "ctr");
        assert_eq!(name, "ffffffffffff");

        let (name, kind) = service_label("/system.slice/nginx.service", &names);
        assert_eq!((name.as_str(), kind), ("nginx.service", "svc"));

        // podman（libpod-）与 containerd 命名同样归容器
        let (_, kind) = service_label("/system.slice/libpod-1234.scope", &names);
        assert_eq!(kind, "ctr");
        assert_eq!(
            container_id_from_path("/system.slice/cri-containerd-AbCd.scope").as_deref(),
            Some("abcd")
        );
    }

    #[test]
    fn service_label_resolves_v1_docker_dir_and_flags_unresolved() {
        // CentOS 7 进程级兜底的路径是 /docker/<64位全ID>（没有 docker- 前缀与 .scope）
        let full = "0323dfeccafe864d4c932470dbfaf4d2aa7354ca55900fcd7bc54afa7a949968";
        let path = format!("/docker/{full}");
        let raw = IoRaw {
            devs: Vec::new(),
            services: vec![SvcCounters {
                path: path.clone(),
                read: 1,
                write: 2,
            }],
            services_supported: true,
            unsupported_reason: None,
            services_source: "proc",
        };
        // 名称缓存为空：退 12 位短 ID，并判定为「无名容器」→ collector 会补查名称
        let mut names = HashMap::new();
        assert!(has_unresolved_containers(&raw, &names));
        let (name, kind) = service_label(&path, &names);
        assert_eq!((name.as_str(), kind), ("0323dfeccafe", "ctr"));
        // 缓存命中（键为 docker ps --no-trunc 的全 ID）：显示容器名
        names.insert(full.to_string(), "es750".to_string());
        assert!(!has_unresolved_containers(&raw, &names));
        let (name, kind) = service_label(&path, &names);
        assert_eq!((name.as_str(), kind), ("es750", "ctr"));

        // 全是 systemd 服务的主机不需要补查容器名称
        let only_svc = IoRaw {
            devs: Vec::new(),
            services: vec![SvcCounters {
                path: "/system.slice/nginx.service".into(),
                read: 1,
                write: 2,
            }],
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        assert!(!has_unresolved_containers(&only_svc, &HashMap::new()));
    }

    #[test]
    fn build_payload_first_round_is_zero() {
        let raw = IoRaw {
            devs: parse_diskstats(DISKSTATS),
            services: vec![SvcCounters {
                path: "/system.slice/nginx.service".into(),
                read: 1000,
                write: 2000,
            }],
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let p = build_io_payload(&raw, None, Instant::now(), &HashMap::new(), false);
        assert_eq!(p.read_rate, 0.0);
        assert_eq!(p.write_rate, 0.0);
        assert_eq!(p.services.len(), 1);
        assert_eq!(p.services[0].read, 0.0);
        assert!(p.services_supported);
    }

    #[test]
    fn build_payload_rates_and_sorting() {
        let base = Instant::now();
        let prev = IoRaw {
            devs: vec![DevCounters {
                name: "sda".into(),
                read: 0,
                write: 0,
            }],
            services: vec![
                SvcCounters {
                    path: "/system.slice/a.service".into(),
                    read: 0,
                    write: 0,
                },
                SvcCounters {
                    path: "/system.slice/b.service".into(),
                    read: 0,
                    write: 0,
                },
            ],
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let cur = IoRaw {
            devs: vec![DevCounters {
                name: "sda".into(),
                // 2 秒内读 1024 扇区 = 512KB → 256KB/s
                read: 1024 * SECTOR_BYTES,
                write: 1024 * 1024,
            }],
            services: vec![
                SvcCounters {
                    path: "/system.slice/a.service".into(),
                    read: 1000,
                    write: 0,
                },
                SvcCounters {
                    path: "/system.slice/b.service".into(),
                    read: 4000,
                    write: 0,
                },
            ],
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let p = build_io_payload(
            &cur,
            Some(&(base, prev)),
            base + Duration::from_secs(2),
            &HashMap::new(),
            false,
        );
        // 2 秒内 sda 读 1024 扇区 = 512KB → 256KB/s；写 1MB → 512KB/s
        assert!((p.read_rate - 256.0 * 1024.0).abs() < 1.0);
        assert!((p.write_rate - 512.0 * 1024.0).abs() < 1.0);
        // 合计降序：b(4000/2s) 在 a(1000/2s) 之前
        assert_eq!(p.services[0].name, "b.service");
        assert_eq!(p.services[0].read, 2000.0);
        assert_eq!(p.services[1].read, 500.0);
    }

    #[test]
    fn build_payload_truncates_to_top_n() {
        let base = Instant::now();
        let svcs: Vec<SvcCounters> = (0..TOP_IO_SERVICES + 5)
            .map(|i| SvcCounters {
                path: format!("/system.slice/s{i:02}.service"),
                read: i as u64,
                write: 0,
            })
            .collect();
        let cur = IoRaw {
            devs: Vec::new(),
            services: svcs.clone(),
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let prev = IoRaw {
            devs: Vec::new(),
            services: svcs.into_iter().map(|mut s| { s.read = 0; s }).collect(),
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let p = build_io_payload(
            &cur,
            Some(&(base, prev)),
            base + Duration::from_secs(1),
            &HashMap::new(),
            false,
        );
        assert_eq!(p.services.len(), TOP_IO_SERVICES);
        // 最大的留下
        assert_eq!(p.services[0].name, format!("s{:02}.service", TOP_IO_SERVICES + 4));
    }

    #[test]
    fn build_payload_unsupported_keeps_empty_services() {
        let raw = IoRaw {
            devs: Vec::new(),
            services: Vec::new(),
            services_supported: false,
            unsupported_reason: Some("该主机使用 cgroup v1，无服务级 IO 统计"),
            services_source: "",
        };
        let p = build_io_payload(&raw, None, Instant::now(), &HashMap::new(), false);
        assert!(!p.services_supported);
        assert!(p.services.is_empty());
    }

    #[test]
    fn build_payload_full_mode_keeps_all_services() {
        // 弹窗订阅模式：榜单字段留空、全量进 all，且不截断
        let base = Instant::now();
        let n = TOP_IO_SERVICES + 8;
        let svcs: Vec<SvcCounters> = (0..n)
            .map(|i| SvcCounters {
                path: format!("/system.slice/s{i:02}.service"),
                read: i as u64 * 100,
                write: 0,
            })
            .collect();
        let cur = IoRaw {
            devs: Vec::new(),
            services: svcs.clone(),
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        let prev = IoRaw {
            devs: Vec::new(),
            services: svcs.into_iter().map(|mut s| { s.read = 0; s }).collect(),
            services_supported: true,
            unsupported_reason: None,
            services_source: "v2",
        };
        // 弹窗订阅模式：榜单照常有（侧栏要看），全量进 all，且不截断
        let p = build_io_payload(
            &cur,
            Some(&(base, prev)),
            base + Duration::from_secs(1),
            &HashMap::new(),
            true,
        );
        assert_eq!(p.services.len(), TOP_IO_SERVICES);
        assert_eq!(p.all.len(), n);
        // 全量同样按合计降序
        assert_eq!(p.all[0].name, format!("s{:02}.service", n - 1));
        // 榜单与全量一致（榜单是全量的前 N 条）
        assert_eq!(p.services[0].name, p.all[0].name);
    }

    #[test]
    fn payload_stays_within_frame_budget() {
        // 0x06 帧 payload 红线 4KB（metrics-design.md §1）。这里按最坏情况压测：
        // 满榜 12 条 + 全是长名字 + 速率取 4 位整数位，io 块自身必须远小于红线，
        // 给 cpu/mem/net/disks/procs 留足余量
        let services: Vec<IoServicePayload> = (0..TOP_IO_SERVICES)
            .map(|i| IoServicePayload {
                name: format!("systemd-some-very-long-unit-name-{i:02}.service"),
                kind: if i % 2 == 0 { "svc" } else { "ctr" },
                read: 999_999_999.0,
                write: 999_999_999.0,
            })
            .collect();
        let payload = IoPayload {
            read_rate: 999_999_999.0,
            write_rate: 999_999_999.0,
            services,
            all: Vec::new(),
            services_supported: true,
            unsupported_reason: String::new(),
            services_source: String::new(),
        };
        let json = serde_json::to_vec(&payload).expect("serialize");
        assert!(
            json.len() < 2048,
            "io 块 {} 字节，需给整帧 4KB 红线留余量",
            json.len()
        );
    }

    #[test]
    fn io_script_is_standalone_with_markers() {
        // 独立脚本：自带段标记与跑完标记，不依赖主采集脚本的 @@END@@
        assert!(IO_SCRIPT.contains("@@IO@@"));
        assert!(IO_SCRIPT.contains("@@IOSVC@@"));
        assert!(IO_SCRIPT.contains("@@IOPROC@@"));
        assert!(IO_SCRIPT.contains("@@IOEND@@"));
        assert!(IO_SCRIPT.contains("/proc/diskstats"));
        // 版本判定看 cgroup.controllers（v2 标志），不看 system.slice 目录
        assert!(IO_SCRIPT.contains("cgroup.controllers"));
        assert!(IO_SCRIPT.contains("io:v2"));
        assert!(IO_SCRIPT.contains("io:v1"));
        assert!(IO_SCRIPT.contains("io:units:"));
        // 跑完标记必须在最后（截断即作废）
        assert!(IO_SCRIPT.trim_end().ends_with("echo @@IOEND@@"));
    }

    #[test]
    fn io_script_uses_single_awk_per_section() {
        // 瘦身目标：blkio 段与进程级段各只 fork 一次 awk（4.2 实测原先是
        // 460 次 + 1729 次 fork，合计 1.5s）。awk 出现次数多了就说明没瘦干净。
        let awks = IO_SCRIPT.matches("awk '").count();
        assert!(
            awks <= 2,
            "IO 脚本里 awk 进程数应为 2（blkio 段 + 进程级段），实际 {awks}"
        );
        // 也不能再有「逐文件 for 循环 + cat」的写法
        assert!(!IO_SCRIPT.contains("for f in /sys/fs/cgroup/blkio/*/*/blkio.io_service_bytes; do\n      cat"));
    }

    #[test]
    fn io_script_quotes_are_balanced() {
        // awk 程序用单引号包住：引号必须成对，否则远端 sh 直接语法错误。
        // （踩过的坑：进程级兜底段多留了一个右括号 `')`，整段 awk 没跑起来，
        //   输出只剩十几行——单测挡住，不靠真机才发现）
        let q = IO_SCRIPT.matches('\'').count();
        assert_eq!(q % 2, 0, "IO 脚本里单引号数量为奇数（{q}）：远端 sh 会报语法错误");
        // 进程级兜底段是管道（不是命令替换），收尾只能是单引号，不能是 `')`
        assert!(IO_SCRIPT.contains("    '\n"), "进程级 awk 收尾缺失");
        assert!(
            !IO_SCRIPT.contains("    ')\n"),
            "进程级 awk 收尾多了一个右括号（管道不是命令替换）"
        );
    }

    #[test]
    fn parse_io_script_output_splits_sections() {
        let text = "\
@@IO@@
   8       0 sda 1000 0 2000 50 500 0 4000 60 0 0 0
@@IOSVC@@
io:v2
io:units:yes
io:/system.slice/nginx.service
8:0 rbytes=100 wbytes=200 rios=1 wios=1 dbytes=0 dios=0
@@IOEND@@
";
        let raw = parse_io_script_output(text).expect("脚本完整");
        assert_eq!(raw.devs.len(), 1);
        assert_eq!(raw.devs[0].name, "sda");
        assert_eq!(raw.devs[0].read, 2000 * SECTOR_BYTES);
        assert_eq!(raw.services.len(), 1);
        assert!(raw.services_supported);
        assert_eq!(raw.services_source, "v2");
    }

    #[test]
    fn parse_io_script_output_rejects_truncated() {
        // 缺 @@IOEND@@ = 脚本被超时截断，半截数据算速率是错的 → 整次作废
        let text = "\
@@IO@@
   8       0 sda 1000 0 2000 50 500 0 4000 60 0 0 0
@@IOSVC@@
io:v2
";
        assert!(parse_io_script_output(text).is_none());
    }

    #[test]
    fn parse_io_script_output_v1_uses_proc_fallback() {
        // CentOS 7：blkio 计数全 0 → 脚本只留 io:blkio:zero 标记并转进程级兜底
        let text = "\
@@IO@@
   8       0 sda 1000 0 2000 50 500 0 4000 60 0 0 0
@@IOSVC@@
io:v1
io:units:yes
io:blkio:zero
@@IOPROC@@
iop:/system.slice/nginx.service 1000 200
io:procn:1
@@IOEND@@
";
        let raw = parse_io_script_output(text).expect("脚本完整");
        assert_eq!(raw.services.len(), 1);
        assert_eq!(raw.services[0].path, "/system.slice/nginx.service");
        assert_eq!(raw.services[0].read, 1000);
        assert!(raw.services_supported);
        assert_eq!(raw.services_source, "proc");
    }
}
