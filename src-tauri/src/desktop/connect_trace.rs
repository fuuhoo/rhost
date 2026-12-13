//! 连接过程检测：把一次桌面连接的握手拆成若干阶段，逐段计时并推给前端。
//!
//! 对标 motty 的连接卡片（`internal/workbench/connect_page.go`）：那边是 SSH
//! 语义的四段（连接服务器 / 核对主机密钥 / 登录 / 打开 Shell），每段一个状态
//! （等待 / 进行中 / 完成 / 失败），卡片底部显示总耗时，失败时给出一块失败面板。
//!
//! motty 本身**没有** RDP 的分阶段计时，所以这里的阶段不是照抄它的划分，而是按
//! RDP 协议栈**实际可观测**的信号切分——每个阶段都有一个确定的事件触发：
//!
//! | 阶段 | 触发信号 |
//! |---|---|
//! | 连接服务器 | 传输通道打开（TCP 直连或 SSH 隧道） |
//! | 加密与认证 | 协议栈的 `Authentication` 事件（TLS + CredSSP/NLA 完成） |
//! | 远端桌面尺寸 | 协议栈的 `DesktopSize` 事件（服务端下发桌面尺寸） |
//! | 能力协商与激活 | 协议栈的 `Connected` 事件（客户端确认激活，连接建立） |
//! | 首帧画面 | 第一帧像素到达（画面进后端帧通道） |
//!
//! 阶段之间是**顺序推进**的：每收到一个信号就结束当前阶段、点亮下一个。
//! 失败时把错误归到当时正在进行的那一段，前端据此告诉用户「卡在哪一步」。
//!
//! 快照是**全量**的：每次状态变化都把整个阶段表推给前端，前端不必自己拼状态，
//! 丢一帧也只是少一次刷新，不会算错。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use tokio::sync::mpsc;

/// 一个阶段的定义（标识与标题）
pub struct StageDef {
    /// 阶段标识（前端按它定位，不随文案变化）
    pub key: &'static str,
    /// 阶段标题（展示用）
    pub title: &'static str,
}

/// RDP 的五个阶段
pub const RDP_STAGES: &[StageDef] = &[
    StageDef {
        key: "server",
        title: "连接服务器",
    },
    StageDef {
        key: "auth",
        title: "加密与认证",
    },
    StageDef {
        key: "desktop",
        title: "远端桌面尺寸",
    },
    StageDef {
        key: "activation",
        title: "能力协商与激活",
    },
    StageDef {
        key: "frame",
        title: "首帧画面",
    },
];

/// VNC 的三个阶段（VNC 没有能力协商与尺寸协商这两步）
pub const VNC_STAGES: &[StageDef] = &[
    StageDef {
        key: "server",
        title: "连接服务器",
    },
    StageDef {
        key: "auth",
        title: "安全握手",
    },
    StageDef {
        key: "frame",
        title: "首帧画面",
    },
];

/// 单个阶段的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StageState {
    /// 还没轮到
    Pending,
    /// 正在做
    Active,
    /// 已完成
    Done,
    /// 失败
    Failed,
}

/// 整条连接的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TraceState {
    /// 还在连
    Running,
    /// 连上了
    Done,
    /// 断了
    Failed,
}

/// 阶段快照（推给前端的一行）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageSnapshot {
    /// 阶段标识
    pub key: &'static str,
    /// 阶段标题
    pub title: &'static str,
    /// 阶段状态
    pub state: StageState,
    /// 阶段开始的时刻（相对连接开始，单位毫秒）；还没开始为 None
    pub started_at_ms: Option<u64>,
    /// 已完成阶段的耗时（毫秒）；进行中为 None
    pub ms: Option<u64>,
    /// 补充说明（协议细节、失败原因）
    pub detail: String,
}

/// 整条连接的快照（推给前端的一张表）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSnapshot {
    /// 各阶段
    pub stages: Vec<StageSnapshot>,
    /// 整体状态
    pub state: TraceState,
    /// 总耗时（毫秒）
    pub total_ms: u64,
    /// 失败原因
    pub error: Option<String>,
    /// 失败发生在哪个阶段（阶段标识）
    pub failed_stage: Option<&'static str>,
    /// 第几次尝试（剪贴板通道不被支持时会降级重连一次）
    pub attempt: u32,
}

/// 阶段内部状态
struct StageEntry {
    def: &'static StageDef,
    state: StageState,
    started_at: Option<Instant>,
    ms: Option<u64>,
    detail: String,
}

/// 轨迹的共享状态
struct Inner {
    stages: Vec<StageEntry>,
    state: TraceState,
    error: Option<String>,
    failed_stage: Option<&'static str>,
    attempt: u32,
    started_at: Instant,
}

/// 连接轨迹：克隆廉价（内部是 Arc），可以同时交给命令层与协议栈线程。
#[derive(Clone)]
pub struct ConnectTrace {
    inner: Arc<Mutex<Inner>>,
    tx: Option<mpsc::Sender<TraceSnapshot>>,
}

impl ConnectTrace {
    /// 新建一条轨迹：第一个阶段立刻进入「进行中」
    ///
    /// `tx` 为 None 时不往外推（独立测试用）。
    pub fn new(defs: &'static [StageDef], tx: Option<mpsc::Sender<TraceSnapshot>>) -> Self {
        let stages = defs
            .iter()
            .map(|def| StageEntry {
                def,
                state: StageState::Pending,
                started_at: None,
                ms: None,
                detail: String::new(),
            })
            .collect();
        let trace = Self {
            inner: Arc::new(Mutex::new(Inner {
                stages,
                state: TraceState::Running,
                error: None,
                failed_stage: None,
                attempt: 1,
                started_at: Instant::now(),
            })),
            tx,
        };
        trace.begin_next();
        // 先推一次初始状态：前端据此把连接卡片亮出来（哪怕还没等到任何信号）
        trace.emit();
        trace
    }

    /// 当前正在进行的阶段（没有就找第一个还没开始的）
    fn active_index(inner: &Inner) -> Option<usize> {
        if let Some(i) = inner
            .stages
            .iter()
            .position(|s| s.state == StageState::Active)
        {
            return Some(i);
        }
        inner
            .stages
            .iter()
            .position(|s| s.state == StageState::Pending)
    }

    /// 点亮下一个还没开始的阶段
    fn begin_next(&self) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if inner.state != TraceState::Running {
            return;
        }
        if let Some(i) = inner
            .stages
            .iter()
            .position(|s| s.state == StageState::Pending)
        {
            inner.stages[i].state = StageState::Active;
            inner.stages[i].started_at = Some(Instant::now());
        }
    }

    /// 结束当前阶段并点亮下一个
    ///
    /// `detail` 是这一阶段的补充说明（协议细节）。已经结束（成功或失败）时
    /// 不再改动——失败的轨迹要保持失败，不能被后来的信号「洗白」。
    pub fn advance(&self, detail: &str) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if inner.state != TraceState::Running {
            return;
        }
        let Some(i) = Self::active_index(&inner) else {
            return;
        };
        let now = Instant::now();
        if let Some(start) = inner.stages[i].started_at {
            inner.stages[i].ms = Some(now.duration_since(start).as_millis() as u64);
        }
        inner.stages[i].state = StageState::Done;
        if !detail.is_empty() {
            inner.stages[i].detail = detail.to_string();
        }
        // 全部阶段都完成了 → 整条连接结束
        if inner.stages.iter().all(|s| s.state == StageState::Done) {
            inner.state = TraceState::Done;
        }
        drop(inner);
        self.begin_next();
        self.emit();
    }

    /// 失败：归到当前正在进行的阶段
    ///
    /// `error` 是给用户看的失败原因。
    pub fn fail(&self, error: &str) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if inner.state != TraceState::Running {
            return;
        }
        let Some(i) = Self::active_index(&inner) else {
            return;
        };
        let now = Instant::now();
        if let Some(start) = inner.stages[i].started_at {
            inner.stages[i].ms = Some(now.duration_since(start).as_millis() as u64);
        }
        inner.stages[i].state = StageState::Failed;
        inner.stages[i].detail = error.to_string();
        inner.state = TraceState::Failed;
        inner.error = Some(error.to_string());
        inner.failed_stage = Some(inner.stages[i].def.key);
        drop(inner);
        self.emit();
    }

    /// 降级重连：整条轨迹重来一遍（阶段清空、计时归零）
    pub fn retry(&self) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        inner.stages = inner
            .stages
            .iter()
            .map(|s| StageEntry {
                def: s.def,
                state: StageState::Pending,
                started_at: None,
                ms: None,
                detail: String::new(),
            })
            .collect();
        inner.state = TraceState::Running;
        inner.error = None;
        inner.failed_stage = None;
        inner.attempt += 1;
        inner.started_at = Instant::now();
        drop(inner);
        self.begin_next();
        self.emit();
    }

    /// 当前的整条快照
    pub fn snapshot(&self) -> TraceSnapshot {
        let inner = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let now = Instant::now();
        TraceSnapshot {
            stages: inner
                .stages
                .iter()
                .map(|s| StageSnapshot {
                    key: s.def.key,
                    title: s.def.title,
                    state: s.state,
                    started_at_ms: s
                        .started_at
                        .map(|t| t.duration_since(inner.started_at).as_millis() as u64),
                    ms: s.ms,
                    detail: s.detail.clone(),
                })
                .collect(),
            state: inner.state,
            total_ms: now.duration_since(inner.started_at).as_millis() as u64,
            error: inner.error.clone(),
            failed_stage: inner.failed_stage,
            attempt: inner.attempt,
        }
    }

    /// 把当前快照推给前端
    ///
    /// 推不出去就丢掉：快照是全量的，下一次会带上完整状态，丢一帧不影响正确性。
    fn emit(&self) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let snap = self.snapshot();
        let _ = tx.try_send(snap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace() -> ConnectTrace {
        ConnectTrace::new(RDP_STAGES, None)
    }

    #[test]
    fn 第一个阶段立刻开始() {
        let t = trace();
        let snap = t.snapshot();
        assert_eq!(snap.stages.len(), 5);
        assert_eq!(snap.stages[0].state, StageState::Active);
        assert_eq!(snap.stages[1].state, StageState::Pending);
        assert_eq!(snap.state, TraceState::Running);
    }

    #[test]
    fn 推进会依次点亮下一段() {
        let t = trace();
        t.advance("TLS + NLA");
        let snap = t.snapshot();
        assert_eq!(snap.stages[0].state, StageState::Done);
        assert_eq!(snap.stages[0].detail, "TLS + NLA");
        assert_eq!(snap.stages[1].state, StageState::Active);
    }

    #[test]
    fn 全部阶段走完即结束() {
        let t = trace();
        for _ in 0..5 {
            t.advance("x");
        }
        let snap = t.snapshot();
        assert_eq!(snap.state, TraceState::Done);
        assert!(snap.stages.iter().all(|s| s.state == StageState::Done));
    }

    #[test]
    fn 失败归到正在进行的阶段且不再被覆盖() {
        let t = trace();
        t.advance("TCP 直连");
        t.fail("服务端拒绝了凭据");
        let snap = t.snapshot();
        assert_eq!(snap.state, TraceState::Failed);
        assert_eq!(snap.failed_stage, Some("auth"));
        assert_eq!(snap.stages[1].state, StageState::Failed);
        assert_eq!(snap.error.as_deref(), Some("服务端拒绝了凭据"));
        // 失败是终态：后来的信号不能把它洗白
        t.advance("迟到的信号");
        let snap = t.snapshot();
        assert_eq!(snap.state, TraceState::Failed);
        assert_eq!(snap.stages[1].state, StageState::Failed);
    }

    #[test]
    fn 降级重连把轨迹清空重来() {
        let t = trace();
        t.advance("TCP 直连");
        t.fail("通道不支持");
        t.retry();
        let snap = t.snapshot();
        assert_eq!(snap.state, TraceState::Running);
        assert_eq!(snap.attempt, 2);
        assert_eq!(snap.stages[0].state, StageState::Active);
        assert!(snap.stages.iter().all(|s| s.detail.is_empty()));
        assert!(snap.error.is_none());
    }

    #[test]
    fn 快照能序列化成前端要的字段名() {
        let t = trace();
        t.advance("TCP 直连");
        let json = serde_json::to_string(&t.snapshot()).expect("序列化");
        assert!(json.contains("\"startedAtMs\""));
        assert!(json.contains("\"failedStage\""));
        assert!(json.contains("\"totalMs\""));
        assert!(json.contains("\"pending\""));
    }
}
