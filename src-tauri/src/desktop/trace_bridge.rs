//! 把 ironrdp（用 tracing）的日志接到我们自己的日志（log）上
//!
//! 为什么需要：ironrdp 内部的判断全在 tracing 里（显示控制通道就绪没、
//! 文件列表通告了没），我们只装了 `log`，两边不通——查协议栈行为时什么也
//! 看不到，只能靠猜。
//!
//! 自己实现一个极简 Subscriber，不引新依赖（tracing-subscriber 会把依赖树
//! 拖大，而这里只需要「把消息转发到 log」这一件事）。
//!
//! 用法：设 `RHOST_RDP_TRACE=1` 打开；级别由 `RHOST_RDP_TRACE_LEVEL` 决定
//! （默认 info）。只转日志内容，不做格式化器。

use std::sync::atomic::{AtomicU8, Ordering};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};

/// 全局开关：0=关 1=开
static ENABLED: AtomicU8 = AtomicU8::new(0);
/// 只转发这个级别及以上的日志（编号见 `level_rank`）
static LEVEL: AtomicU8 = AtomicU8::new(2);

/// tracing 的级别排序（从低到高）
fn level_rank(level: &Level) -> u8 {
    match *level {
        Level::TRACE => 0,
        Level::DEBUG => 1,
        Level::INFO => 2,
        Level::WARN => 3,
        Level::ERROR => 4,
    }
}

/// 按环境变量初始化（幂等）
pub fn init_from_env() {
    let on = std::env::var("RHOST_RDP_TRACE")
        .map(|v| v != "0" && !v.is_empty())
        .unwrap_or(false);
    if !on {
        return;
    }
    let lvl = std::env::var("RHOST_RDP_TRACE_LEVEL")
        .unwrap_or_else(|_| "info".to_string())
        .to_ascii_lowercase();
    let v = match lvl.as_str() {
        "trace" => 0,
        "debug" => 1,
        "warn" => 3,
        "error" => 4,
        _ => 2,
    };
    LEVEL.store(v, Ordering::Relaxed);
    ENABLED.store(1, Ordering::Relaxed);
    // 只装一次：重复调用会失败，忽略即可
    let _ = tracing::subscriber::set_global_default(TraceSubscriber);
}

/// 把 tracing 级别映射到我们的 log 级别
fn to_log_level(level: &Level) -> log::Level {
    match *level {
        Level::TRACE => log::Level::Trace,
        Level::DEBUG => log::Level::Debug,
        Level::INFO => log::Level::Info,
        Level::WARN => log::Level::Warn,
        Level::ERROR => log::Level::Error,
    }
}

/// 收集一条事件的字段
struct FieldVisitor(String);

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(field.name());
        self.0.push('=');
        self.0.push_str(&format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(field.name());
        self.0.push('=');
        self.0.push_str(value);
    }
}

/// 极简 Subscriber：把事件转成 `log::` 调用
struct TraceSubscriber;

impl Subscriber for TraceSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        if ENABLED.load(Ordering::Relaxed) == 0 {
            return false;
        }
        // 认证相关（NTLM / CredSSP）的事件会带原始令牌与握手数据，属于凭据材料，
        // 不落到我们的日志里；查剪贴板、画面、通道也用不到它们
        let target = metadata.target();
        if target.starts_with("sspi") || target.starts_with("ironrdp_connector::credssp") {
            return false;
        }
        level_rank(metadata.level()) >= LEVEL.load(Ordering::Relaxed)
    }

    fn max_level_hint(&self) -> Option<tracing_core::LevelFilter> {
        Some(tracing_core::LevelFilter::TRACE)
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        // tracing 0.1 的消息文本也在字段里（名为 message），整体 record 就能取到
        let mut visitor = FieldVisitor(String::new());
        event.record(&mut visitor);
        let target = event.metadata().target().to_string();
        let text = visitor.0;
        log::log!(
            target: "ironrdp",
            to_log_level(event.metadata().level()),
            "{target}: {text}"
        );
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}
