//! 出帧节奏：把一段时间内到达的变化合成一帧（RDP / VNC 共用）
//!
//! 协议后端把画面切成小块逐个送来（RDP 的 AVC 通道是 64×64 的方块、位图通道是
//! 128 行的横条；VNC 服务端把整屏拆成 128×64 的瓦片，一屏就是几百块）；每来一块
//! 就编码一帧、传一帧，渲染侧就得跟着重画一次——画面于是「一格一格」地变。
//!
//! 这里按两档节奏合并：
//!
//! - **普通交互**（包括滚动、拖窗口这类大范围更新）：最后一块到达后再等
//!   3ms 静默就出帧，最晚从第一块算起 16ms（≈60 帧/秒）。把同一批网络包
//!   里的相邻脏块并进一帧，又不会明显增加延迟；空闲时不排任何定时器，
//!   也就不会有轮询。
//! - **首屏照料**（刚连上、刚换分辨率，服务端还在把第一幅画面拆成多批送来）：
//!   若按 16ms 出帧，屏幕上就只出现刚拼好的一排格子，看起来像格子一帧一帧
//!   刷过去。这一档给更宽的合并窗口（静默 12ms / 最多 100ms），并在本批
//!   累计脏区基本拼满整屏（≥85%）后立刻出帧——画面整片出现，而不是逐排补。
//!
//! 首屏照料**不是**「拼完整过一次就退出」：服务端在尺寸变化后第一条更新往往
//! 就是整屏快照（覆盖 100%），按覆盖退出的结果是登录页真正逐块到达的那些
//! 更新全走普通档，首屏档形同虚设。退出条件按时间/静默走：首屏整屏呈现过
//! 之后静默满 [`INITIAL_SETTLE`]，或首屏照料超过 [`INITIAL_WINDOW`] 兜底窗口。
//! 之后即便整屏重绘（滚动、拖窗口）也走普通档——不能把持续的大范围更新
//! 压成 10 帧/秒，那正是「不跟手」的来源。
//!
//! - **跨轮合并**（VNC 专用，经 [`Batch::note_adaptive`] 的 `coalesce_ok` 开启）：
//!   首屏之后远程自发的大范围重绘（新开窗口、切换页面），VNC 服务端会把它
//!   拆成十几轮增量逐轮送来，每轮只有一小片新脏区；每轮完就出帧，屏幕上
//!   就一块一块替换（拖影/逐块展开）。无用户输入时给这一档更宽的合并窗口
//!   （静默 60ms / 最多 160ms），把相邻几轮攒成整片再上屏；但连续不停的大
//!   范围更新（视频、动画）合并超过 [`COALESCE_MAX_STREAM`] 就回退普通节奏，
//!   等静默 [`COALESCE_RESET_QUIET`] 后下一次再重新允许。

use std::time::{Duration, Instant};

pub(crate) const QUIET_GAP: Duration = Duration::from_millis(3);
pub(crate) const MAX_HOLD: Duration = Duration::from_millis(16);
pub(crate) const LARGE_QUIET_GAP: Duration = Duration::from_millis(12);
pub(crate) const LARGE_MAX_HOLD: Duration = Duration::from_millis(100);
/// 本批累计脏区覆盖率达到它，这一屏基本拼完整了，尽快出帧
pub(crate) const COMPLETE_COVERAGE: f64 = 0.85;
/// 首屏照料兜底窗口：连接/换分辨率后最多照顾这么久
pub(crate) const INITIAL_WINDOW: Duration = Duration::from_secs(8);
/// 首屏整屏呈现过之后，静默这么久没有新变化就退出首屏照料
pub(crate) const INITIAL_SETTLE: Duration = Duration::from_millis(300);
/// 通道满之后隔多久再试送扣住的帧
pub(crate) const RETRY_GAP: Duration = Duration::from_millis(5);
/// 跨轮合并的触发门槛：本批累计脏区覆盖率达到它才算「大范围重绘」
/// （小修小补如光标闪烁、输入框插入符仍走普通档，保持低延迟）
pub(crate) const COALESCE_COVERAGE: f64 = 0.02;
/// 跨轮合并的静默窗口：最后一块到达后再等这么久没新块就出帧
pub(crate) const COALESCE_QUIET_GAP: Duration = Duration::from_millis(60);
/// 跨轮合并的最大等待：从本批第一块算起最多压这么久，不能无限等
pub(crate) const COALESCE_MAX_HOLD: Duration = Duration::from_millis(160);
/// 连续跨轮合并的最长持续时间：超过后回退普通节奏（防视频/动画被压成低帧率）
pub(crate) const COALESCE_MAX_STREAM: Duration = Duration::from_millis(700);
/// 这波重绘静默这么久之后，下一块才算新的一波（重新允许跨轮合并）
pub(crate) const COALESCE_RESET_QUIET: Duration = Duration::from_millis(300);

/// 一批变化的合并状态
///
/// 每次收到画面更新都调用 [`Batch::note`] 重算 `flush_at`；定时器到点出帧后
/// 调 [`Batch::finish`] 清空。
pub(crate) struct Batch {
    /// 本批第一块变化到达的时刻（用来兜住最大等待）
    first: Option<Instant>,
    /// 本批最近一块变化到达的时刻（用来算静默间隙）
    last: Option<Instant>,
    /// 本批累计见过的最大脏区覆盖率（比例只会随合并越来越大）
    coverage: f64,
    /// 下一帧的发出时刻
    pub(crate) flush_at: Option<Instant>,
    /// 刚连上/刚换分辨率：还在首屏照料期
    initial_pending: bool,
    /// 首屏照料起点（兜底窗口）
    initial_at: Instant,
    /// 最近一次收到变化的时刻（**不**随出帧清空：用来判断静默）
    last_note: Option<Instant>,
    /// 首屏已经整屏呈现过至少一次
    initial_full: bool,
    /// 跨轮合并的起点（连续大范围重绘从何时开始合并；静默后清空）
    coalesce_from: Option<Instant>,
}

impl Batch {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            first: None,
            last: None,
            coverage: 0.0,
            flush_at: None,
            initial_pending: true,
            initial_at: now,
            last_note: Some(now),
            initial_full: false,
            coalesce_from: None,
        }
    }

    /// 记入一块新变化；`coverage` 是合入后画面缓冲的累计脏区比例
    ///
    /// 不允许跨轮合并（RDP 与 VNC 交互中的行为）。
    pub(crate) fn note(&mut self, now: Instant, coverage: f64) {
        self.note_adaptive(now, coverage, false);
    }

    /// 记入一块新变化，`coalesce_ok` 为 true 时允许「跨轮合并」（见文件顶部说明）
    pub(crate) fn note_adaptive(&mut self, now: Instant, coverage: f64, coalesce_ok: bool) {
        // 退出首屏照料：兜底窗口到了，或者首屏整屏已经呈现过且静默了一段
        // （这时新来的变化属于之后的交互，不能再享受首屏的大合并窗口）。
        if self.initial_pending {
            let timed_out = now.saturating_duration_since(self.initial_at) >= INITIAL_WINDOW;
            let quiet = self
                .last_note
                .map(|at| now.saturating_duration_since(at) >= INITIAL_SETTLE)
                .unwrap_or(false);
            if timed_out || (self.initial_full && quiet) {
                self.initial_pending = false;
            }
        }
        // 跨轮合并状态：静默够久说明上一波重绘已经结束，重新允许合并
        if self
            .last_note
            .map_or(true, |at| now.saturating_duration_since(at) >= COALESCE_RESET_QUIET)
        {
            self.coalesce_from = None;
        }
        self.last_note = Some(now);
        let first = *self.first.get_or_insert(now);
        self.last = Some(now);
        self.coverage = self.coverage.max(coverage);
        let complete = self.coverage >= COMPLETE_COVERAGE;
        let large = self.initial_pending;
        if large && !complete {
            let deadline = (now + LARGE_QUIET_GAP).min(first + LARGE_MAX_HOLD);
            self.flush_at = Some(deadline);
            return;
        }
        // 跨轮合并只在「非首屏、本批还没拼满、这块变化本身就占一大片、当前无用户
        // 输入」时启用；连续合并超过上限说明是持续动画/视频，回退普通节奏
        let mut coalesce_now = coalesce_ok && !large && !complete && coverage >= COALESCE_COVERAGE;
        if coalesce_now {
            match self.coalesce_from {
                Some(from) => {
                    if now.saturating_duration_since(from) > COALESCE_MAX_STREAM {
                        coalesce_now = false;
                    }
                }
                None => self.coalesce_from = Some(now),
            }
        }
        let (quiet, max_hold) = if coalesce_now {
            (COALESCE_QUIET_GAP, COALESCE_MAX_HOLD)
        } else {
            (QUIET_GAP, MAX_HOLD)
        };
        let deadline = (now + quiet).min(first + max_hold);
        self.flush_at = Some(deadline);
    }

    /// 首屏/尺寸变化：重新进入「首屏照料」并丢弃上一批未发完的变化
    pub(crate) fn restart_initial(&mut self, now: Instant) {
        self.initial_pending = true;
        self.initial_at = now;
        self.initial_full = false;
        self.last_note = Some(now);
        self.first = None;
        self.last = None;
        self.coverage = 0.0;
        self.flush_at = None;
        self.coalesce_from = None;
    }

    /// 出帧完成：清空本批；本批已覆盖整屏时记下「首屏整屏已呈现」
    ///
    /// **不再**因为一批覆盖率达到 85% 就退出首屏照料（见文件顶部说明与
    /// [`INITIAL_SETTLE`]）：退出只由静默时间与兜底窗口决定。
    pub(crate) fn finish(&mut self) {
        if self.initial_pending && self.coverage >= COMPLETE_COVERAGE {
            self.initial_full = true;
        }
        self.first = None;
        self.last = None;
        self.coverage = 0.0;
        self.flush_at = None;
    }
}

/// 定时器醒来时这一批是否到期：只认 `flush_at`，统计周期到点不算
pub(crate) fn flush_due(batch: &Batch, now: Instant) -> bool {
    batch.flush_at.is_some_and(|at| now >= at)
}

/// 试图把一帧送进画面通道的结果
pub(crate) enum SendOutcome {
    Sent,
    /// 通道满：帧原样退回，由调用方扣着下次再试（画面帧不能丢）
    Full(Vec<u8>),
    Closed,
}

pub(crate) fn try_send_frame(
    frames: &tokio::sync::mpsc::Sender<Vec<u8>>,
    payload: Vec<u8>,
) -> SendOutcome {
    match frames.try_send(payload) {
        Ok(()) => SendOutcome::Sent,
        Err(tokio::sync::mpsc::error::TrySendError::Full(p)) => SendOutcome::Full(p),
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 首屏碎块等拼完整再出帧() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 第一块只占 5%：还在首屏，按大范围重绘等待（最后一块后 12ms）
        b.note(t0 + Duration::from_millis(2), 0.05);
        assert_eq!(
            b.flush_at,
            Some(t0 + Duration::from_millis(14)),
            "碎块到达后应多等一会儿，别 3ms 就成半成品帧"
        );
        // 陆续拼到 30%：仍然按大范围重绘等待
        b.note(t0 + Duration::from_millis(4), 0.30);
        assert_eq!(b.flush_at, Some(t0 + Duration::from_millis(16)));
        // 拼到 90%（整屏基本完整）：改走短静默，尽快呈现整片画面
        b.note(t0 + Duration::from_millis(6), 0.90);
        assert_eq!(b.flush_at, Some(t0 + Duration::from_millis(9)));
    }

    #[test]
    fn 大范围重绘也有最大等待上限() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 每 5ms 来一块、始终只拼到一半：第 100ms 必须兜底出帧，不能无限等
        for i in 0..20 {
            b.note(t0 + Duration::from_millis(5 * i), 0.5);
        }
        assert_eq!(
            b.flush_at,
            Some(t0 + Duration::from_millis(100)),
            "大范围重绘不能超过 100ms 还不呈现"
        );
    }

    #[test]
    fn 首屏整屏呈现后立刻来的碎块仍按首屏节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 尺寸变化后第一条更新往往就是整屏快照：呈现完它只记下「整屏呈现过」
        b.note(t0, 1.0);
        b.finish();
        assert!(
            b.initial_pending,
            "单凭一批覆盖整屏不能退出首屏照料（否则后续碎块全走普通档）"
        );
        // 紧接着到达的碎块（同一次首屏绘制的后续部分）仍按大合并窗口
        let t1 = t0 + Duration::from_millis(10);
        b.note(t1, 0.1);
        assert_eq!(b.flush_at, Some(t1 + LARGE_QUIET_GAP));
    }

    #[test]
    fn 首屏呈现后静默一段时间再来的变化走普通节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 静默超过 INITIAL_SETTLE 后的更新属于普通交互
        let t1 = t0 + INITIAL_SETTLE + Duration::from_millis(100);
        b.note(t1, 0.5);
        assert!(!b.initial_pending, "首屏呈现且静默后应退出照料");
        assert_eq!(b.flush_at, Some(t1 + QUIET_GAP));
    }

    #[test]
    fn 首屏照料有兜底窗口() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        let t1 = t0 + INITIAL_WINDOW + Duration::from_millis(1);
        b.note(t1, 0.02);
        assert!(!b.initial_pending, "超过兜底窗口后不再按首屏合并");
        assert_eq!(b.flush_at, Some(t1 + QUIET_GAP));
    }

    #[test]
    fn 首屏完成后大范围更新也走短节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 首屏整屏呈现后静默 400ms：之后滚动/拖窗口属于普通交互
        let base = t0 + Duration::from_millis(400);
        for i in 0..6 {
            b.note(base + Duration::from_millis(2 * i), 0.5);
        }
        assert!(!b.initial_pending);
        // 第一块在 base，最近一块在 base+10ms：静默到 base+13ms，上限 base+16ms
        assert_eq!(
            b.flush_at,
            Some(base + Duration::from_millis(13)),
            "普通大范围更新应按短静默快出帧"
        );
    }

    #[test]
    fn 首屏完成后小变化恢复短静默() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        let t1 = t0 + Duration::from_millis(400);
        b.note(t1, 0.02);
        assert!(!b.initial_pending);
        assert_eq!(
            b.flush_at,
            Some(t1 + QUIET_GAP),
            "普通小变化应保持低延迟"
        );
    }

    #[test]
    fn 普通交互最多等十六毫秒() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 先等首屏静默期过去，再让一大片小变化一块接一块不断来
        let base = t0 + Duration::from_millis(400);
        b.note(base, 0.02);
        assert!(!b.initial_pending);
        for i in 1..8 {
            b.note(base + Duration::from_millis(2 * i), 0.03);
        }
        // 第一块在 base，最近一块在 base+14：静默到 base+17，但上限 base+16 更早
        assert_eq!(b.flush_at, Some(base + MAX_HOLD));
    }

    #[test]
    fn 统计周期不截断未到期的合并窗口() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 统计周期在 t0+5s 醒来；本批第一块在 t0+5s-1ms 到达（首屏档静默 12ms）
        let note_at = t0 + Duration::from_secs(5) - Duration::from_millis(1);
        b.note(note_at, 0.05);
        assert_eq!(b.flush_at, Some(note_at + LARGE_QUIET_GAP));
        // 统计 tick 到点（t0+5s）时本批还差 11ms 才到期：不应判定该出帧
        assert!(!flush_due(&b, t0 + Duration::from_secs(5)));
        // 到点（含恰好等于）才该出帧
        assert!(flush_due(&b, note_at + LARGE_QUIET_GAP));
    }

    #[test]
    fn 非首屏大范围重绘在无输入时跨轮合并() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 首屏静默期之后，远程自发的大范围重绘（覆盖率 10%）
        let base = t0 + Duration::from_millis(400);
        b.note_adaptive(base, 0.10, true);
        assert!(!b.initial_pending);
        assert_eq!(
            b.flush_at,
            Some(base + COALESCE_QUIET_GAP),
            "大范围重绘应按跨轮合并窗口等待，不要一轮就出半成品帧"
        );
        // 下一轮瓦片 20ms 后到：静默窗口顺延，但受最大等待约束
        b.note_adaptive(base + Duration::from_millis(20), 0.20, true);
        assert_eq!(b.flush_at, Some(base + Duration::from_millis(80)));
        for i in 2..20 {
            b.note_adaptive(base + Duration::from_millis(20 * i), 0.30, true);
        }
        assert_eq!(
            b.flush_at,
            Some(base + COALESCE_MAX_HOLD),
            "跨轮合并不能超过最大等待"
        );
    }

    #[test]
    fn 用户输入期间大范围重绘不合并() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        let base = t0 + Duration::from_millis(400);
        b.note_adaptive(base, 0.50, false);
        assert!(!b.initial_pending);
        assert_eq!(
            b.flush_at,
            Some(base + QUIET_GAP),
            "交互中（coalesce_ok=false）要低延迟出帧"
        );
        // 小变化（低于门槛）即便允许也不合并
        b.finish();
        b.note_adaptive(base + Duration::from_millis(20), 0.01, true);
        assert_eq!(b.flush_at, Some(base + Duration::from_millis(20) + QUIET_GAP));
    }

    #[test]
    fn 持续大范围重绘超过合并上限后回退普通节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 每 50ms 来一轮大范围重绘：前 700ms 内合并，之后回退普通节奏
        let base = t0 + Duration::from_millis(400);
        for i in 0..=15 {
            let at = base + Duration::from_millis(50 * i);
            b.note_adaptive(at, 0.2, true);
            let expected = if at.saturating_duration_since(base) > COALESCE_MAX_STREAM {
                at + QUIET_GAP
            } else {
                at + COALESCE_QUIET_GAP
            };
            assert_eq!(b.flush_at, Some(expected), "第 {i} 轮的出帧时刻不对");
            b.finish();
        }
        // 这波更新停下超过静默重置时间后，新一波大范围重绘重新允许合并
        let t2 = base + Duration::from_millis(50 * 15) + COALESCE_RESET_QUIET
            + Duration::from_millis(100);
        b.note_adaptive(t2, 0.2, true);
        assert_eq!(b.flush_at, Some(t2 + COALESCE_QUIET_GAP));
    }
}
