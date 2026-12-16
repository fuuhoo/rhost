//! 磁盘 IO 采集在真实主机上的端到端验证。
//!
//! 用 `RHOST_E2E_HOST/PORT/USER/PASSWORD` 指向任意真实 SSH 主机（例如 CentOS 7
//! 的 cgroup v1 机器），跑一次真实的 IO 采集脚本，断言：
//! - 脚本能拿到 cgroup 版本标记与「服务层级可用」标记；
//! - 解析端能把采集到的行解析成服务列表（v1 的 blkio 或 v2 的 io.stat 都行），
//!   或者给出明确的降级原因（而不是「悄悄什么都没有」）。
//!
//! 密码只从环境变量取，测试不打印它。
//!
//! 用法：
//!   RHOST_E2E_HOST=172.17.4.3 RHOST_E2E_PORT=22 RHOST_E2E_USER=root \
//!   RHOST_E2E_PASSWORD='…' cargo test --test ssh_e2e io_capture -- --nocapture

use std::time::Duration;

use rhost_lib::ssh::session::SshSession;
use rhost_lib::ssh::{AuthMethod, HostKeyCheck, HostKeyPolicy, SessionConfig};

fn test_cfg() -> SessionConfig {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let host = env("RHOST_E2E_HOST", "127.0.0.1");
    let user = env("RHOST_E2E_USER", "test");
    // 密码优先取环境变量；没有就从系统钥匙串按主机 id 取（复刻应用的存储路径）
    let password = std::env::var("RHOST_E2E_PASSWORD").ok().or_else(|| {
        let host_id = std::env::var("RHOST_E2E_HOST_ID").ok()?;
        rhost_lib::test_helpers::stored_password_for_test(&host_id)
    });
    SessionConfig {
        host,
        port: env("RHOST_E2E_PORT", "2222").parse().unwrap_or(2222),
        username: user,
        auth: AuthMethod::Password(password.unwrap_or_else(|| "rhost123".into())),
        cols: 120,
        rows: 32,
        motd: false,
        color_prompt: true,
        env: vec![],
        motd_logo: String::new(),
        keepalive: None,
        connect_timeout: None,
        host_key: HostKeyPolicy::SkipForTests,
        single_channel: false,
        sftp_only: false,
        jump_chain: Vec::new(),
    }
}

/// 真实跑一次 IO 采集脚本（与 metrics 采集器用的同一段独立脚本）。
/// 返回原始输出，交给单测解析。
async fn collect_io_script() -> String {
    let (session, _frame_rx) = SshSession::connect(test_cfg(), "ioe2e001")
        .await
        .expect("连接失败：检查 RHOST_E2E_* 环境变量");
    // 采集脚本本体与 metrics/io.rs 的 IO_SCRIPT 保持一致
    let script = rhost_lib::test_helpers::io_script_for_test();
    let out = session
        .exec_collect(&script, Duration::from_secs(15))
        .await
        .expect("执行采集脚本失败");
    out.output
}

/// 探测 CentOS 7（cgroup v1）上 blkio.io_service_bytes 的真实格式。
///
/// 这台机器的 blkio 文件格式与 v2 的 io.stat 完全不同，且 `/blkio/docker/`
/// 这类目录是容器之上的聚合层（扫到会与子容器重复计数）——都要按真实格式处理，
/// 不能照着文档猜。
#[tokio::test]
async fn io_probe_blkio_format() {
    let raw = collect_io_script().await;
    // 只看前 40 行 blkio 段
    let mut in_svc = false;
    let mut shown = 0;
    for line in raw.lines() {
        if line.starts_with("@@IOSVC@@") {
            in_svc = true;
            continue;
        }
        if !in_svc {
            continue;
        }
        println!("RAW| {line}");
        shown += 1;
        if shown > 40 {
            break;
        }
    }

    // 直接看原始文件内容（不经 awk 归一）
    let (session, _rx) = SshSession::connect(test_cfg(), "ioprobe01")
        .await
        .expect("连接失败");
    for cmd in [
        "echo '=== 原始行（带设备号）==='; head -4 /sys/fs/cgroup/blkio/system.slice/crond/blkio.io_service_bytes 2>/dev/null | cat -A | head -4",
        "echo '=== 有 IO 的服务（找非零）==='; for f in /sys/fs/cgroup/blkio/system.slice/*/blkio.io_service_bytes; do s=$(cat $f 2>/dev/null | head -1); case \"$s\" in *0) ;; *) echo \"$f => $s\"; break;; esac; done",
        "echo '=== docker 下非零 ==='; for f in /sys/fs/cgroup/blkio/docker/*/blkio.io_service_bytes; do s=$(cat $f 2>/dev/null | head -1); case \"$s\" in *0) ;; *) echo \"$f => $s\"; break;; esac; done",
        "echo '=== 顶层聚合目录 ==='; head -3 /sys/fs/cgroup/blkio/docker/blkio.io_service_bytes 2>/dev/null | cat -A",
        "echo '=== blkio 控制��是否启用 ==='; cat /sys/fs/cgroup/blkio/blkio.enable 2>/dev/null; echo '---'; ls /sys/fs/cgroup/blkio/*.enable 2>/dev/null",
        "echo '=== 内核版本 ==='; uname -r",
        "echo '=== cgroup 版本 ==='; ls /sys/fs/cgroup/unified 2>/dev/null && echo HYBRID || echo V1_ONLY",
        "echo '=== 进程级兜底可行性 ==='; head -2 /proc/1/io 2>&1; echo '--- cgroup 行 ---'; cat /proc/1/cgroup 2>&1 | head -5",
        "echo '=== 手动跑兜底段 ==='; np=0; for p in /proc/[0-9]*; do rb=''; sp=''; { while read -r k v; do case \"$k\" in read_bytes:) rb=$v ;; esac; done < \"$p/io\"; } 2>/dev/null; [ -n \"$rb\" ] || continue; while IFS=: read -r hid ctrl cpath; do case \"$ctrl\" in *blkio*) sp=$cpath; break ;; esac; done < \"$p/cgroup\" 2>/dev/null; [ -n \"$sp\" ] || continue; np=$((np+1)); [ $np -le 3 ] && echo \"iop:$sp rb=$rb\"; done; echo \"procn=$np\"",
        "echo '=== blkio 行里 controller 名 ==='; cat /proc/self/cgroup",
    ] {
        let out = session
            .exec_collect(cmd, Duration::from_secs(8))
            .await
            .expect("exec 失败");
        for l in out.output.lines() {
            println!("CMD| {l}");
        }
        println!("---");
    }
}
///
/// 断言「有明确结论」而不是「必须拿到服务」——cgroup v1 且没挂 blkio 的机器
/// 本来就该降级，但必须给出降级原因，不能是空数据。
#[tokio::test]
async fn io_capture_on_real_host() {
    let raw = collect_io_script().await;
    println!("---- 采集输出（前 30 行）----");
    for line in raw.lines().take(30) {
        println!("{line}");
    }

    // 独立脚本：缺 @@IOEND@@ 说明被截断，半截数据不可用
    let (supported, services, reason, source, devs) =
        rhost_lib::test_helpers::parse_io_script_for_test(&raw)
            .expect("IO 采集输出被截断（缺 @@IOEND@@）");

    println!(
        "supported={supported} source={source} reason={reason:?} services={} devs={devs}",
        services.len()
    );
    let nonzero: Vec<_> = services.iter().filter(|s| s.read > 0 || s.write > 0).collect();
    println!("非零服务数={}", nonzero.len());
    for s in nonzero.iter().take(10) {
        println!("  NONZERO {} read={} write={}", s.path, s.read, s.write);
    }
    for s in services.iter().take(10) {
        println!("  {} read={} write={}", s.path, s.read, s.write);
    }

    // 必须有明确结论：要么支持且能列出服务，要么给出原因
    if supported {
        assert!(
            !services.is_empty(),
            "标记为支持却没有服务数据：解析与脚本口径对不上"
        );
    } else {
        assert!(
            reason.is_some(),
            "不支持时必须给出降级原因（否则界面只能说「不支持」，用户无从判断）"
        );
    }

    // 版本标记必须出现：说明脚本跑到了 cgroup 分支判定
    assert!(
        raw.contains("io:v1") || raw.contains("io:v2"),
        "采集输出里没有 cgroup 版本标记：\n{raw}"
    );
    // 整机 diskstats 必须拿到
    assert!(
        raw.contains("@@IO@@"),
        "采集输出里没有 @@IO@@ 段：\n{raw}"
    );
    assert!(devs > 0, "整机设备数为 0：/proc/diskstats 没读到");
}
