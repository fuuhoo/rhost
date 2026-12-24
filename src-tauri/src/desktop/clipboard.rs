//! RDP 剪贴板桥（CLIPRDR 胶水层）。
//!
//! ironrdp-client 自带剪贴板后端，但三个平台待遇不同：Windows 用
//! `WinClipboard`（带文件传输）、Linux 用 `LinuxClipboard`、macOS 落到
//! `StubClipboard`（空实现，剪贴板与文件都不通）。
//!
//! Windows 上还要额外接一层桥：ironrdp-client 自己的 WinClipboard 是在
//! `RdpClient::run()` 里建的，跑在 RDP 会话线程上，没有 Windows 消息循环。
//! WinClipboard 的隐藏监听窗口收不到任何消息（剪贴板变化、远端 PDU 回调都
//! 卡在那里），表现就是「远端复制文字，本机剪贴板里没有」。官方 viewer 的
//! 做法是在主线程（GUI / 消息循环线程）建 WinClipboard，再把
//! `backend_factory()` 用 `with_cliprdr_backend_factory` 交给客户端；这里
//! 的 `windows` 模块同样这么做（还顺手打开 `announce_while_active`，否则
//! 本应用窗口在前台时，拖放上传写的 CF_HDROP 会被焦点抑制、不通告给远端）。
//!
//! macOS 上要真正能用剪贴板与文件传输，得自己接 ironrdp-cliprdr-native 的
//! `MacClipboard`。它有两个硬约束：
//!
//! 1. `NSPasteboard` 只能在**主线程**用：`MacClipboard::new` 在非主线程直接
//!    panic，轮询与析构也必须在同一个线程。
//! 2. `MacClipboard` 不是 `Send`，塞不进 Tauri 的命令 future 或后台任务。
//!
//! 所以这里的做法是：主线程用 `thread_local` 持有桥，协议栈线程通过
//! `AppHandle::run_on_main_thread` 驱动它——建桥、轮询、析构都发生在主线程，
//! 只有「往协议栈投递 CLIPRDR 消息」这一件事留在协议栈线程。
//!
//! 文件传输走**系统剪贴板**，与 Windows RDP 的行为一致：
//!
//! - 远端复制文件 → 远端发来文件列表 → 桥在本机剪贴板上发布稀疏占位
//!   （NSFilePresenter + NSFileCoordinator），访达真正粘贴时才去远端取字节；
//! - 本机复制文件 → 桥把文件清单（FileGroupDescriptorW）发给远端，远端粘贴时
//!   反过来向本机要字节。
//!
//! 另有几条限制，都是上游设计带来的：
//!
//! - ironrdp-cliprdr-native 的 macOS 后端用**进程级单槽**投递文件读取请求，
//!   同一时刻只能有一个剪贴板桥：第二个 RDP 会话拿不到剪贴板（会记日志说明）。
//! - 轮询节奏是自适应的：有文件在传时 16ms 一次，空闲时 200ms 一次。
//!
//! # 通道就绪（最容易踩的坑）
//!
//! 上游把「通道就绪」定义为**远端接受了我们的格式清单**（收到
//! `FormatListResponse::Ok` 才置为 Ready），而 Capabilities 与临时目录是跟着
//! **第一次** `initiate_copy` 一起发出去的。于是：
//!
//! - 第一次通告若走文本/图片通路 → 正常（初始化阶段发出去的那条就带着
//!   Capabilities 与临时目录，远端回应后通道就绪）；
//! - 第一次通告若走文件通路 → `initiate_file_copy` 要求通道已就绪，这条通告
//!   会被直接丢掉；而 Capabilities 与临时目录又只跟着 `initiate_copy` 走，
//!   于是通道永远不就绪——本机文件推不出去、远端文件也拉不下来（两条路
//!   一起哑掉）。
//!
//! 解法两条：
//!
//! 1. 通道未就绪时，先发一条格式清单把通道带起来（这条会带着 Capabilities
//!    与临时目录发出去），真正的内容等就绪后再发；
//! 2. 用上游的 `on_format_list_response` 回调拿「远端已接受」的确证——
//!    上游处理 `FormatListResponse` 时先把通道置为就绪，再回调后端，
//!    所以这个回调既是「就绪了」的信号，也是「远端收下了」的凭据。
//!    有了它就不用再靠固定节奏盲补发：等回应到了再发，多余的通告一条不会有。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ironrdp_cliprdr::backend::CliprdrBackendFactory;

/// 剪贴板事件（后端 → 前端）
#[derive(Debug, Clone)]
pub enum ClipboardNotice {
    /// 远端复制了文件：文件已经放进本机系统剪贴板（访达里 ⌘V 即可保存）
    RemoteFiles {
        /// 文件名（远端给出的名字）
        names: Vec<String>,
        /// 递增序号：前端靠它判断「又来了一批」，同名文件重复传输也能再次提示
        seq: u64,
    },
    /// 本机把文件拖进了画面：文件已放进本机剪贴板，远端按 Ctrl+V 即可取到
    LocalFilesDropped {
        /// 文件名（本机拖进来的）
        names: Vec<String>,
        /// 递增序号：与 `RemoteFiles` 共用计数，前端靠它判断「又来了一批」
        seq: u64,
    },
}

/// 剪贴板事件通道（后端 → 命令层 → 前端）
pub type NoticeSender = tokio::sync::mpsc::Sender<ClipboardNotice>;

/* ============================================================
 *  通知槽：把「本机拖入文件」告诉前端
 *
 *  macOS 的文件通知走剪贴板桥自己的 NOTICE 槽（thread_local，桥在主线程）；
 *  Windows 没有桥（ironrdp-client 自己接原生后端），拖放通知从这里走。
 * ============================================================ */

/// 全局通知槽：命令层建会话时放进来，拖放时取用
static NOTICE_SLOT: std::sync::OnceLock<std::sync::Mutex<Option<NoticeSender>>> =
    std::sync::OnceLock::new();

fn notice_slot() -> &'static std::sync::Mutex<Option<NoticeSender>> {
    NOTICE_SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// 登记会话的通知通道（命令层建会话时调用）
pub fn set_notice_sender(tx: NoticeSender) {
    if let Ok(mut slot) = notice_slot().lock() {
        *slot = Some(tx);
    }
}

/// 通知序号：前端靠它判断「又来了一批」
static NOTICE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 通知前端：本机有文件被拖进了画面
pub fn notify_local_files_dropped(names: Vec<String>) {
    let seq = NOTICE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let tx = {
        let Ok(slot) = notice_slot().lock() else {
            return;
        };
        slot.clone()
    };
    let Some(tx) = tx else {
        log::debug!("没有会话通知通道，拖入文件的提示略过");
        return;
    };
    if let Err(e) = tx.try_send(ClipboardNotice::LocalFilesDropped { names, seq }) {
        log::debug!("拖入文件通知入队失败: {e}");
    }
}

/// 当前平台是否需要自建剪贴板桥
///
/// - macOS：ironrdp-client 只给空实现（StubClipboard），必须自己接 MacClipboard。
/// - Windows：ironrdp-client 会在 `RdpClient::run()` 里自己建 WinClipboard，但那个
///   位置跑在 RDP 会话线程上——没有 Windows 消息循环。WinClipboard 靠一个隐藏监听
///   窗口收 `WM_CLIPBOARDUPDATE` / `WM_CLIPRDR_BACKEND_EVENT`，消息没人抽，剪贴板
///   就整个哑掉（连握手都停在 Initialization）。所以必须自己在主线程建
///   WinClipboard，再把 `backend_factory()` 交给客户端。
/// - 其它平台（Linux）：由 ironrdp-client 自己接原生后端，不需要桥。
pub const NEEDS_NATIVE_BRIDGE: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// macOS 实现：主线程桥 + CLIPRDR 代理 + 文件到达通知
#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ironrdp_cliprdr::backend::{
        ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory,
    };
    use ironrdp_cliprdr::pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
        FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
    };
    use ironrdp_cliprdr_native::MacClipboard;
    use ironrdp_core::AsAny;
    use tauri::AppHandle;

    use super::{ClipboardNotice, NoticeSender};

    // 主线程持有的剪贴板桥（MacClipboard 不是 Send，只能放线程局部存储）
    //
    // 初始化不能写成 const {}：HashSet::new 不是 const fn，惰性初始化即可
    thread_local! {
        static BRIDGE: RefCell<Option<MacClipboard>> = RefCell::new(None);
        // 事件回传通道：远端发来文件列表时通知前端
        static NOTICE: RefCell<Option<NoticeSender>> = RefCell::new(None);
        // 已经报过的占位文件：同一批文件不重复提示
        static REPORTED: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
        // 通道共享状态（协议栈线程与主线程都要碰）
        static STATE: RefCell<Option<Arc<ClipboardState>>> = RefCell::new(None);
    }

    /// 下一次轮询的间隔（毫秒）：有传输在跑就快一点，空闲就慢一点
    static NEXT_DELAY_MS: AtomicU64 = AtomicU64::new(IDLE_DELAY_MS);
    /// 通知序号：前端靠它判断「又来了一批」
    static NOTICE_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 有传输在跑时的轮询间隔（毫秒）
    const BUSY_DELAY_MS: u64 = 16;
    /// 空闲时的轮询间隔（毫秒）
    const IDLE_DELAY_MS: u64 = 200;
    /// 建桥时等主线程响应的上限（毫秒）：主线程被占住就放弃剪贴板，不拖住握手
    const BRIDGE_TIMEOUT_MS: u64 = 5_000;
    /// 通道未就绪时，重新「带通道」的间隔（毫秒）
    const BOOTSTRAP_RETRY_MS: u64 = 1_500;
    /// 「带通道」最多试几次
    const MAX_BOOTSTRAP_TRIES: u32 = 8;
    /// 文件清单发出后，等远端回应的间隔（毫秒）
    const FILE_RETRY_MS: u64 = 1_500;
    /// 文件清单最多补发几次
    const MAX_FILE_TRIES: u32 = 6;

    /// 待送达的本机文件清单
    struct PendingFiles {
        /// 文件清单（远端粘贴时按这个清单来要字节）
        files: Vec<FileDescriptor>,
        /// 已经补发过几次
        tries: u32,
        /// 下次补发的时间
        next_at: Instant,
    }

    /// 剪贴板通道的共享状态（协议栈线程与主线程都要碰）
    #[derive(Default)]
    struct ClipboardState {
        /// 输入发送端（往协议栈投递 CLIPRDR 消息）
        input: std::sync::Mutex<Option<ironrdp_client::rdp::RdpInputSender>>,
        /// 通道是否已就绪（远端接受了我们的格式清单）
        ready: AtomicBool,
        /// 待送达的本机文件清单（通道就绪前被丢掉的）
        pending_files: std::sync::Mutex<Option<PendingFiles>>,
        /// 待送达的「向远端请求格式」请求（远端→本机方向，通道就绪前被丢掉的）
        pending_paste: std::sync::Mutex<Option<ClipboardFormatId>>,
        /// 我们一共发出了多少条格式清单
        ///
        /// 远端对我们每一条格式清单都会回应一条 `FormatListResponse`，顺序
        /// 一一对应，所以「第几条发出的」就能对上「第几条回应」。
        lists_sent: AtomicU64,
        /// 已经收到多少条回应
        lists_acked: AtomicU64,
        /// 文件清单是第几条发出的（0 表示当前没有待确认的文件清单）
        file_list_index: AtomicU64,
        /// 下次「带通道」的时间
        next_bootstrap: std::sync::Mutex<Option<Instant>>,
        /// 「带通道」已经试了几次
        bootstrap_tries: AtomicU32,
    }

    /// CLIPRDR 消息代理：把桥产生的事件转成协议栈输入事件
    ///
    /// 桥本身在协议栈线程上被回调（backend 由 CLIPRDR 通道驱动），所以这里的
    /// 实现必须 Send。
    struct RdpClipboardProxy {
        state: Arc<ClipboardState>,
    }

    impl std::fmt::Debug for RdpClipboardProxy {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RdpClipboardProxy").finish_non_exhaustive()
        }
    }

    impl ClipboardMessageProxy for RdpClipboardProxy {
        fn send_clipboard_message(&self, message: ClipboardMessage) {
            // 记一笔：CLIPRDR 通道是「静默」的，不记日志的话出问题时无从查起
            match &message {
                ClipboardMessage::SendInitiateCopy(formats) => {
                    log::info!(
                        "RDP 剪贴板：本机内容已变化，向远端通告格式 {}",
                        format_names(formats)
                    );
                }
                ClipboardMessage::SendInitiateFileCopy(files) => {
                    log::info!("RDP 剪贴板：向远端通告 {} 个本机文件", files.len());
                }
                ClipboardMessage::SendInitiatePaste(format) => {
                    log::info!(
                        "RDP 剪贴板：远端有内容，向远端请求格式 0x{:x}",
                        format.value()
                    );
                }
                _ => {}
            }
            match message {
                ClipboardMessage::SendInitiateFileCopy(files) => {
                    if self.state.ready.load(Ordering::SeqCst) {
                        // 通道已就绪：直接把文件清单交给远端。
                        // 清单先留一份，等远端回应确认了再作废（没确认就补发）。
                        *self.state.pending_files.lock().expect("pending 锁") = Some(PendingFiles {
                            files: files.clone(),
                            tries: 0,
                            next_at: Instant::now() + Duration::from_millis(FILE_RETRY_MS),
                        });
                        deliver_file_list(&self.state, files);
                    } else {
                        // 通道未就绪：上游要求就绪才收文件通告，这条会被直接丢掉。
                        // 先把通道带起来，文件清单等就绪后再发。
                        *self.state.pending_files.lock().expect("pending 锁") = Some(PendingFiles {
                            files,
                            tries: 0,
                            next_at: Instant::now() + Duration::from_millis(FILE_RETRY_MS),
                        });
                        bootstrap(&self.state);
                    }
                }
                ClipboardMessage::SendInitiateCopy(formats) => {
                    // 文本/图片通告作废了待送达的文件清单：远端剪贴板只有一份内容
                    *self.state.pending_files.lock().expect("pending 锁") = None;
                    // 同样作废待送达的粘贴请求：本机内容都变了，之前要的那份远端
                    // 内容不再需要，否则会在就绪后拉一份过期的回来
                    *self.state.pending_paste.lock().expect("pending 锁") = None;
                    send_format_list(&self.state, formats);
                }
                ClipboardMessage::SendInitiatePaste(format) => {
                    if self.state.ready.load(Ordering::SeqCst) {
                        send_to_stack(&self.state, ClipboardMessage::SendInitiatePaste(format));
                    } else {
                        // 通道未就绪：这条请求同样会被丢掉。远端复制的东西就白复制了，
                        // 所以先记下来，通道就绪后补发。
                        *self.state.pending_paste.lock().expect("pending 锁") = Some(format);
                        bootstrap(&self.state);
                    }
                }
                other => {
                    send_to_stack(&self.state, other);
                }
            }
        }
    }

    /// 把一条剪贴板消息投进协议栈
    fn send_to_stack(state: &Arc<ClipboardState>, message: ClipboardMessage) {
        let input = state.input.lock().expect("input 锁").clone();
        if let Some(input) = input {
            if let Err(e) = input.send_clipboard(message) {
                log::warn!("RDP 剪贴板消息入队失败: {e}");
            }
        }
    }

    /// 发一条格式清单（远端会回应一条 FormatListResponse）
    fn send_format_list(state: &Arc<ClipboardState>, formats: Vec<ClipboardFormat>) {
        state.lists_sent.fetch_add(1, Ordering::SeqCst);
        send_to_stack(state, ClipboardMessage::SendInitiateCopy(formats));
    }

    /// 把通道带起来：发一条格式清单
    ///
    /// 上游在通道初始化阶段会把 Capabilities 与临时目录跟这条格式清单一起
    /// 发出去，远端回应后通道就绪；这时候再把真正的内容发出去就不会被丢。
    fn bootstrap(state: &Arc<ClipboardState>) {
        log::info!("RDP 剪贴板：通道尚未就绪，先发一条格式清单把它带起来");
        send_format_list(
            state,
            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
        );
    }

    /// 把本机文件清单交给远端（只有通道就绪时才会真正发出去）
    fn deliver_file_list(state: &Arc<ClipboardState>, files: Vec<FileDescriptor>) {
        // 记下这是第几条格式清单：远端的回应按顺序一一对应，靠它对上号
        let index = state.lists_sent.fetch_add(1, Ordering::SeqCst) + 1;
        state.file_list_index.store(index, Ordering::SeqCst);
        send_to_stack(state, ClipboardMessage::SendInitiateFileCopy(files));
    }

    /// 通道就绪后，把之前被丢掉的请求补发出去
    fn flush_pending(state: &Arc<ClipboardState>) {
        // 已经有文件清单在途（正等远端确认）就先不重复发：
        // 每发一条就会多一条回应，而回应又会回调这里，不挡一下就成了死循环
        if state.file_list_index.load(Ordering::SeqCst) == 0 {
            // 本机文件清单
            let files = {
                let pending = state.pending_files.lock().expect("pending 锁");
                pending.as_ref().map(|p| p.files.clone())
            };
            if let Some(files) = files {
                log::info!(
                    "RDP 剪贴板：通道就绪，补发本机文件清单（{} 个文件）",
                    files.len()
                );
                deliver_file_list(state, files);
                if let Some(pending) = state.pending_files.lock().expect("pending 锁").as_mut() {
                    pending.next_at = Instant::now() + Duration::from_millis(FILE_RETRY_MS);
                }
            }
        }
        // 远端→本机的粘贴请求
        let format = state.pending_paste.lock().expect("pending 锁").take();
        if let Some(format) = format {
            log::info!(
                "RDP 剪贴板：通道就绪，补发向远端请求格式 0x{:x}",
                format.value()
            );
            send_to_stack(state, ClipboardMessage::SendInitiatePaste(format));
        }
    }

    /// 通道还没就绪时周期性地重新「带通道」；就绪后补发没被确认的文件清单
    fn drive_pending(state: &Arc<ClipboardState>) {
        let now = Instant::now();
        if !state.ready.load(Ordering::SeqCst) {
            // 只在还有待送达的内容时才值得重试
            let has_pending = state.pending_files.lock().expect("pending 锁").is_some()
                || state.pending_paste.lock().expect("pending 锁").is_some();
            if !has_pending {
                return;
            }
            {
                let mut next = state.next_bootstrap.lock().expect("bootstrap 锁");
                if let Some(t) = *next
                    && now < t
                {
                    return;
                }
                *next = Some(now + Duration::from_millis(BOOTSTRAP_RETRY_MS));
            }
            let tries = state.bootstrap_tries.fetch_add(1, Ordering::SeqCst) + 1;
            if tries > MAX_BOOTSTRAP_TRIES {
                log::warn!(
                    "RDP 剪贴板：连续 {} 次带通道都没等到远端回应，先放弃（再复制一次内容即可）",
                    MAX_BOOTSTRAP_TRIES
                );
                return;
            }
            log::info!("RDP 剪贴板：重新带通道（第 {tries} 次）");
            bootstrap(state);
            return;
        }
        // 通道已就绪：把还没送出去的粘贴请求补发掉（远端→本机方向）
        let format = state.pending_paste.lock().expect("pending 锁").take();
        if let Some(format) = format {
            log::info!(
                "RDP 剪贴板：补发向远端请求格式 0x{:x}",
                format.value()
            );
            send_to_stack(state, ClipboardMessage::SendInitiatePaste(format));
        }
        // 通道已就绪：远端一直没确认文件清单的话，补发一次
        let due = {
            let mut pending = state.pending_files.lock().expect("pending 锁");
            match pending.as_mut() {
                Some(p) if p.tries < MAX_FILE_TRIES && now >= p.next_at => {
                    p.tries += 1;
                    p.next_at = now + Duration::from_millis(FILE_RETRY_MS);
                    Some(p.files.clone())
                }
                _ => None,
            }
        };
        if let Some(files) = due {
            log::info!("RDP 剪贴板：远端还没确认文件清单，补发一次");
            deliver_file_list(state, files);
        }
        // 补发到上限仍没等到远端确认：放弃并说清楚（措辞要对得上实际——
        // 远端是「没回话」，不代表没收到，所以不写「未送达」）
        let give_up = {
            let mut pending = state.pending_files.lock().expect("pending 锁");
            match pending.as_mut() {
                Some(p) if p.tries >= MAX_FILE_TRIES => {
                    let n = p.tries;
                    *pending = None;
                    Some(n)
                }
                _ => None,
            }
        };
        if let Some(n) = give_up {
            log::warn!(
                "RDP 剪贴板：已尝试 {} 次都没等到远端的确认，先不再补发（再复制一次文件即可重试）",
                n
            );
        }
    }

    /// 格式清单的可读描述（写日志用）
    fn format_names(formats: &[ClipboardFormat]) -> String {
        formats
            .iter()
            .map(|f| match f.name() {
                Some(name) => name.value().to_string(),
                None => format!("0x{:x}", f.id().value()),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// 包一层的原生后端：只为多听一个信号——远端是否接受了我们的格式清单
    ///
    /// 上游只在**远端接受了我们的格式清单**之后才把通道置为就绪，而这个
    /// 回调是唯一能拿到这个事实的地方：上游处理 `FormatListResponse` 时先
    /// 把通道置为就绪，再回调后端。所以它既是「就绪了」的信号，也是「远端
    /// 收下了」的凭据。
    struct ObservedBackend {
        inner: Box<dyn CliprdrBackend>,
        state: Arc<ClipboardState>,
    }

    impl std::fmt::Debug for ObservedBackend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ObservedBackend").finish_non_exhaustive()
        }
    }

    impl AsAny for ObservedBackend {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl CliprdrBackend for ObservedBackend {
        fn temporary_directory(&self) -> &str {
            self.inner.temporary_directory()
        }

        fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
            self.inner.client_capabilities()
        }

        fn on_ready(&mut self) {
            self.inner.on_ready();
        }

        fn on_request_format_list(&mut self) {
            self.inner.on_request_format_list();
        }

        fn on_format_list_response(&mut self, ok: bool) {
            self.inner.on_format_list_response(ok);
            // 远端对我们发出的每一条格式清单都会回应一条，顺序一一对应
            let acked = self.state.lists_acked.fetch_add(1, Ordering::SeqCst) + 1;
            let file_index = self.state.file_list_index.load(Ordering::SeqCst);
            // 这条回应是不是在回应文件清单（序号对得上才算）。
            // 必须在补发之前算：补发会把 file_list_index 挪到下一条上，
            // 之后再比就永远对不上号（每补发一次就多一次回应，无限循环）。
            let is_file_response = file_index != 0 && file_index == acked;
            if ok {
                if !self.state.ready.swap(true, Ordering::SeqCst) {
                    log::info!("RDP 剪贴板：远端接受了格式清单，通道就绪");
                }
                if is_file_response {
                    // 回应正好对上文件清单：远端收下了，清单不用再发
                    self.state.file_list_index.store(0, Ordering::SeqCst);
                    *self.state.pending_files.lock().expect("pending 锁") = None;
                    log::info!("RDP 剪贴板：远端已接受本机文件清单");
                }
                // 通道就绪：把之前被丢掉的请求补发出去
                flush_pending(&self.state);
            } else {
                log::warn!("RDP 剪贴板：远端拒绝了我们的格式清单");
                if is_file_response {
                    // 远端拒了文件清单：上游会清掉自己的文件列表，我们留着清单
                    // 稍后重试（远端可能只是这一刻没空收）
                    self.state.file_list_index.store(0, Ordering::SeqCst);
                    {
                        let mut pending = self.state.pending_files.lock().expect("pending 锁");
                        if let Some(p) = pending.as_mut() {
                            p.tries += 1;
                            p.next_at = Instant::now() + Duration::from_millis(FILE_RETRY_MS);
                        }
                    }
                }
            }
        }

        fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
            self.inner.on_process_negotiated_capabilities(capabilities);
        }

        fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
            self.inner.on_remote_copy(available_formats);
        }

        fn on_format_data_request(&mut self, request: FormatDataRequest) {
            self.inner.on_format_data_request(request);
        }

        fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
            self.inner.on_format_data_response(response);
        }

        fn on_file_contents_request(&mut self, request: FileContentsRequest) {
            self.inner.on_file_contents_request(request);
        }

        fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
            self.inner.on_file_contents_response(response);
        }

        fn on_lock(&mut self, data_id: LockDataId) {
            self.inner.on_lock(data_id);
        }

        fn on_unlock(&mut self, data_id: LockDataId) {
            self.inner.on_unlock(data_id);
        }

        // 下面这几个回调上游是「有默认实现」的：漏掉转发不会编译报错，
        // 但会静默吞掉事件（远端→本机的文件列表就走这里），所以必须逐个转发。

        /// 远端发来的文件清单（远端→本机方向的入口）
        fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
            self.inner.on_remote_file_list(files, clip_data_id);
        }

        /// 出站锁被清理（下载完成/超时）
        fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
            self.inner.on_outgoing_locks_cleared(clip_data_ids);
        }

        /// 出站锁因剪贴板变化而过期
        fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
            self.inner.on_outgoing_locks_expired(clip_data_ids);
        }

        /// 单调时钟（上游用它算锁超时）
        fn now_ms(&self) -> u64 {
            self.inner.now_ms()
        }
    }

    /// 工厂：每次建通道都套一层观测后端
    struct ObservedFactory {
        inner: Box<dyn CliprdrBackendFactory + Send>,
        state: Arc<ClipboardState>,
    }

    impl std::fmt::Debug for ObservedFactory {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ObservedFactory").finish_non_exhaustive()
        }
    }

    impl CliprdrBackendFactory for ObservedFactory {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            Box::new(ObservedBackend {
                inner: self.inner.build_cliprdr_backend(),
                state: self.state.clone(),
            })
        }
    }

    /// 在主线程上创建剪贴板桥，返回交给协议栈的工厂
    fn create_bridge(
        input: ironrdp_client::rdp::RdpInputSender,
        notice: NoticeSender,
    ) -> Result<Box<dyn CliprdrBackendFactory + Send>, String> {
        let taken = BRIDGE.with(|slot| slot.borrow().is_some());
        if taken {
            // ironrdp-cliprdr-native 的 macOS 后端用进程级单槽投递文件读取请求：
            // 两个桥同时存在会互相抢这个槽，第二个会话只能没有剪贴板
            return Err("本机剪贴板桥已被另一个 RDP 会话占用".to_string());
        }
        let state = Arc::new(ClipboardState::default());
        *state.input.lock().expect("input 锁") = Some(input.clone());
        let clipboard =
            MacClipboard::new(RdpClipboardProxy { state: state.clone() }).map_err(|e| e.to_string())?;
        log::info!("RDP 剪贴板桥已接上（macOS 原生桥，主线程轮询）");
        // 套一层观测后端：只为多听一个信号——远端是否接受了我们的格式清单
        let factory: Box<dyn CliprdrBackendFactory + Send> = Box::new(ObservedFactory {
            inner: clipboard.backend_factory(),
            state: state.clone(),
        });
        BRIDGE.with(|slot| *slot.borrow_mut() = Some(clipboard));
        NOTICE.with(|slot| *slot.borrow_mut() = Some(notice));
        // 已经存在的占位文件算旧账，不重复提示
        REPORTED.with(|slot| *slot.borrow_mut() = staged_files().into_iter().collect());
        STATE.with(|slot| *slot.borrow_mut() = Some(state));
        Ok(factory)
    }

    /// 主线程轮询一次：处理 CLIPRDR 回调、侦测本机剪贴板变化、驱动文件下载
    fn poll_once() {
        let busy = BRIDGE.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(clipboard) = slot.as_mut() else {
                return false;
            };
            clipboard.poll();
            clipboard.needs_poll()
        });
        // 有传输在跑时加快轮询：文件是按块下来的，轮询太慢会拖住整体速度
        NEXT_DELAY_MS.store(
            if busy { BUSY_DELAY_MS } else { IDLE_DELAY_MS },
            Ordering::Relaxed,
        );
        report_new_files();
        // 通道就绪前被丢掉的请求，在这里按节奏补发
        STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                drive_pending(state);
            }
        });
    }

    /// 远端发来的文件落到本机后，把占位文件名报给前端
    ///
    /// 判据是「暂存目录里多出了占位文件」：远端发来文件列表时，桥会在系统
    /// 临时目录里建好占位文件（真正的字节要等访达粘贴时才去远端取），
    /// 用户完全看不出「有文件可以粘贴保存」，所以要报一声。
    fn report_new_files() {
        let mut names = Vec::new();
        REPORTED.with(|slot| {
            let mut reported = slot.borrow_mut();
            for path in staged_files() {
                if reported.insert(path.clone())
                    && let Some(name) = path.file_name()
                {
                    names.push(name.to_string_lossy().to_string());
                }
            }
        });
        if names.is_empty() {
            return;
        }
        // 序号从 1 开始：前端靠它区分「还没提示过」与「第几批」
        let seq = NOTICE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        log::info!("远端发来 {} 个文件（已放进本机剪贴板）: {}", names.len(), names.join("、"));
        NOTICE.with(|slot| {
            let notice = slot.borrow();
            if let Some(tx) = notice.as_ref()
                && let Err(e) = tx.try_send(ClipboardNotice::RemoteFiles { names, seq })
            {
                log::debug!("远端文件通知入队失败: {e}");
            }
        });
    }

    /// 列出剪贴板暂存目录里的占位文件
    ///
    /// ironrdp-cliprdr-native 把远端来的文件占位放在系统临时目录下的
    /// `ironrdp-cliprdr/recv-<pid>-<时间戳>/` 里（文件名取自远端，已做安全处理）。
    fn staged_files() -> Vec<PathBuf> {
        let root = std::env::temp_dir().join("ironrdp-cliprdr");
        let mut files = Vec::new();
        collect_files(&root, 0, &mut files);
        files
    }

    /// 递归收集目录下的文件（限深度：远端的相对路径最多再嵌几层）
    fn collect_files(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                collect_files(&path, depth + 1, out);
            } else if meta.is_file() {
                out.push(path);
            }
        }
    }

    /// 把任务投递给主线程
    ///
    /// 投递失败只记日志：主线程已经退出（应用在退出）时没什么可救的，
    /// 但也不该把错误往上抛——剪贴板只是附加能力。返回是否投递成功。
    fn run_on_main(app: &AppHandle, task: impl FnOnce() + Send + 'static) -> bool {
        match app.run_on_main_thread(task) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("投递主线程任务失败: {e}");
                false
            }
        }
    }

    /// 在主线程创建剪贴板桥，返回交给协议栈的工厂
    ///
    /// 调用方在协议栈线程上调用本函数：内部把真正的创建丢给主线程，再等结果。
    /// 主线程迟迟不响应就放弃剪贴板（不能拖住握手）。
    pub fn attach(
        app: &AppHandle,
        input: ironrdp_client::rdp::RdpInputSender,
        notice: NoticeSender,
    ) -> Result<Box<dyn CliprdrBackendFactory + Send>, String> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<
            Result<Box<dyn CliprdrBackendFactory + Send>, String>,
        >(1);
        let app = app.clone();
        app.run_on_main_thread(move || {
            let _ = tx.send(create_bridge(input, notice));
        })
        .map_err(|e| format!("投递主线程任务失败: {e}"))?;
        rx.recv_timeout(Duration::from_millis(BRIDGE_TIMEOUT_MS))
            .map_err(|e| format!("等待主线程创建剪贴板桥失败: {e}"))?
    }

    /// 启动轮询线程：按节奏把「主线程轮询」投递给主线程
    pub fn spawn_poller(app: AppHandle, stop: Arc<AtomicBool>) {
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let delay = NEXT_DELAY_MS.load(Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(delay));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let app = app.clone();
                if !run_on_main(&app, poll_once) {
                    // 主线程没了（应用正在退出）：轮询没有意义，停下
                    break;
                }
            }
        });
    }

    /// 会话结束：在主线程上销毁剪贴板桥
    ///
    /// `MacClipboard` 的析构要清理暂存文件与本机剪贴板的所有权，必须在主线程做。
    pub fn detach(app: &AppHandle) {
        let app = app.clone();
        let _ = run_on_main(&app, || {
            BRIDGE.with(|slot| {
                // 赋 None 触发析构：此刻正是在主线程
                *slot.borrow_mut() = None;
            });
            NOTICE.with(|slot| *slot.borrow_mut() = None);
            STATE.with(|slot| *slot.borrow_mut() = None);
            REPORTED.with(|slot| slot.borrow_mut().clear());
            NEXT_DELAY_MS.store(IDLE_DELAY_MS, Ordering::Relaxed);
        });
    }
}

/// Windows 实现：主线程监听窗口 + CLIPRDR 代理
///
/// 为什么要自建：ironrdp-client 是在 `RdpClient::run()` 里建的 WinClipboard，
/// 那是在 RDP 会话线程上——没有 Windows 消息循环。WinClipboard 靠一个隐藏
/// 监听窗口收 `WM_CLIPBOARDUPDATE` / `WM_CLIPRDR_BACKEND_EVENT`，消息没人抽，
/// 剪贴板就整个哑掉（连握手都停在 Initialization）。而且会话线程是 MTA，远端
/// 文件也贴不进资源管理器（日志里的 `APPTYPE(1)` 警告）。
///
/// 所以照官方 viewer 的做法：在**主线程**（Tauri 的消息循环线程）建 WinClipboard，
/// 把 `backend_factory()` 交给客户端（`with_cliprdr_backend_factory`，客户端就
/// 不再在自己那条线程上建）。监听窗口、剪贴板通知、后端事件全靠主线程的消息
/// 循环派发，不需要另起轮询。
#[cfg(target_os = "windows")]
mod windows {
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    use ::windows::Win32::System::Ole::OleInitialize;
    use ironrdp_cliprdr::backend::{
        ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory,
    };
    use ironrdp_cliprdr_native::WinClipboard;
    use tauri::AppHandle;

    use super::NoticeSender;

    // 主线程持有的监听对象（WinClipboard 不是 Send，只能放线程局部存储）
    thread_local! {
        static BRIDGE: RefCell<Option<WinClipboard>> = RefCell::new(None);
    }

    /// 建桥时等主线程响应的上限（毫秒）：主线程被占住就放弃剪贴板，不拖住握手
    const BRIDGE_TIMEOUT_MS: u64 = 5_000;

    /// CLIPRDR 消息代理：把监听窗口线程产生的消息投给协议栈
    struct RdpClipboardProxy {
        input: ironrdp_client::rdp::RdpInputSender,
    }

    impl std::fmt::Debug for RdpClipboardProxy {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RdpClipboardProxy").finish_non_exhaustive()
        }
    }

    impl ClipboardMessageProxy for RdpClipboardProxy {
        fn send_clipboard_message(&self, message: ClipboardMessage) {
            // 记一笔：CLIPRDR 通道是「静默」的，不记日志的话出问题时无从查起。
            //
            // 文件粘贴失败时最关键的是这三步：远端来问格式数据（FormatData）、
            // 远端来要文件字节（FileContentsRequest）、我们回给远端的字节
            // （FileContentsResponse）。少记任何一步，都只能靠猜。
            match &message {
                ClipboardMessage::SendInitiateCopy(formats) => {
                    log::info!(
                        "RDP 剪贴板：本机内容已变化，向远端通告 {} 种格式",
                        formats.len()
                    );
                }
                ClipboardMessage::SendInitiateFileCopy(files) => {
                    log::info!(
                        "RDP 剪贴板：向远端通告 {} 个本机文件：{}",
                        files.len(),
                        file_names(files)
                    );
                }
                ClipboardMessage::SendInitiatePaste(format) => {
                    log::info!(
                        "RDP 剪贴板：远端有内容，向远端请求格式 0x{:x}",
                        format.value()
                    );
                }
                ClipboardMessage::SendFormatData(resp) => {
                    log::info!(
                        "RDP 剪贴板：回给远端格式数据 {} 字节{}",
                        resp.data().len(),
                        if resp.is_error() { "（出错）" } else { "" }
                    );
                }
                ClipboardMessage::SendFileContentsRequest(req) => {
                    log::info!(
                        "RDP 剪贴板：远端要文件内容：流 {} 位置 {} 请求 {} 字节",
                        req.stream_id,
                        req.position,
                        req.requested_size
                    );
                }
                ClipboardMessage::SendFileContentsResponse(resp) => {
                    if resp.is_error() {
                        log::warn!(
                            "RDP 剪贴板：回给远端的文件内容出错（流 {}）",
                            resp.stream_id()
                        );
                    } else {
                        log::info!(
                            "RDP 剪贴板：回给远端的文件内容 {} 字节（流 {}）",
                            resp.data().len(),
                            resp.stream_id()
                        );
                    }
                }
                ClipboardMessage::Error(e) => {
                    log::warn!("RDP 剪贴板：后端报错 {e}");
                }
            }
            if let Err(e) = self.input.send_clipboard(message) {
                log::warn!("RDP 剪贴板消息入队失败: {e}");
            }
        }
    }

    /// 文件清单的可读摘要：名字 + 大小（大小未知时如实标注）
    fn file_names(files: &[ironrdp_cliprdr::pdu::FileDescriptor]) -> String {
        files
            .iter()
            .map(|f| {
                let size = match f.file_size {
                    Some(n) => format!("{} 字节", n),
                    None => "大小未知".to_string(),
                };
                format!("{}（{}）", f.name, size)
            })
            .collect::<Vec<_>>()
            .join("、")
    }

    /// 观测包装：记录 Cliprdr 回调的顺序（排查文件清单快照错位用）
    ///
    /// 不改变行为，只在 debug 级别记下上层（协议栈）回调过来的先后顺序——
    /// 尤其是 `on_format_list_response`（原生层据此把「当前文件清单」换成
    /// 新的一份）与 `on_lock`（原生层据此给锁挂快照）谁先到。
    struct ObservedFactory {
        inner: Box<dyn CliprdrBackendFactory + Send>,
    }

    impl std::fmt::Debug for ObservedFactory {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ObservedFactory").finish_non_exhaustive()
        }
    }

    impl CliprdrBackendFactory for ObservedFactory {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            Box::new(ObservedBackend {
                inner: self.inner.build_cliprdr_backend(),
            })
        }
    }

    struct ObservedBackend {
        inner: Box<dyn CliprdrBackend>,
    }

    impl std::fmt::Debug for ObservedBackend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ObservedBackend").finish_non_exhaustive()
        }
    }

    impl ironrdp_core::AsAny for ObservedBackend {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl CliprdrBackend for ObservedBackend {
        fn temporary_directory(&self) -> &str {
            self.inner.temporary_directory()
        }
        fn client_capabilities(&self) -> ironrdp_cliprdr::pdu::ClipboardGeneralCapabilityFlags {
            self.inner.client_capabilities()
        }
        fn on_ready(&mut self) {
            log::debug!("RDP 剪贴板回调：on_ready");
            self.inner.on_ready();
        }
        fn on_request_format_list(&mut self) {
            log::debug!("RDP 剪贴板回调：on_request_format_list");
            self.inner.on_request_format_list();
        }
        fn on_format_list_response(&mut self, ok: bool) {
            log::debug!("RDP 剪贴板回调：on_format_list_response ok={ok}");
            self.inner.on_format_list_response(ok);
        }
        fn on_process_negotiated_capabilities(
            &mut self,
            capabilities: ironrdp_cliprdr::pdu::ClipboardGeneralCapabilityFlags,
        ) {
            self.inner.on_process_negotiated_capabilities(capabilities);
        }
        fn on_remote_copy(&mut self, available_formats: &[ironrdp_cliprdr::pdu::ClipboardFormat]) {
            self.inner.on_remote_copy(available_formats);
        }
        fn on_format_data_request(&mut self, request: ironrdp_cliprdr::pdu::FormatDataRequest) {
            self.inner.on_format_data_request(request);
        }
        fn on_format_data_response(
            &mut self,
            response: ironrdp_cliprdr::pdu::FormatDataResponse<'_>,
        ) {
            self.inner.on_format_data_response(response);
        }
        fn on_file_contents_request(
            &mut self,
            request: ironrdp_cliprdr::pdu::FileContentsRequest,
        ) {
            log::debug!(
                "RDP 剪贴板回调：on_file_contents_request stream={} index={} flags={:?} pos={} size={} data_id={:?}",
                request.stream_id,
                request.index,
                request.flags,
                request.position,
                request.requested_size,
                request.data_id
            );
            self.inner.on_file_contents_request(request);
        }
        fn on_file_contents_response(
            &mut self,
            response: ironrdp_cliprdr::pdu::FileContentsResponse<'_>,
        ) {
            self.inner.on_file_contents_response(response);
        }
        fn on_lock(&mut self, data_id: ironrdp_cliprdr::pdu::LockDataId) {
            log::debug!("RDP 剪贴板回调：on_lock data_id={}", data_id.0);
            self.inner.on_lock(data_id);
        }
        fn on_unlock(&mut self, data_id: ironrdp_cliprdr::pdu::LockDataId) {
            log::debug!("RDP 剪贴板回调：on_unlock data_id={}", data_id.0);
            self.inner.on_unlock(data_id);
        }
        fn on_remote_file_list(
            &mut self,
            files: &[ironrdp_cliprdr::pdu::FileDescriptor],
            clip_data_id: Option<u32>,
        ) {
            self.inner.on_remote_file_list(files, clip_data_id);
        }
        fn on_outgoing_locks_cleared(
            &mut self,
            clip_data_ids: &[ironrdp_cliprdr::pdu::LockDataId],
        ) {
            self.inner.on_outgoing_locks_cleared(clip_data_ids);
        }
        fn on_outgoing_locks_expired(
            &mut self,
            clip_data_ids: &[ironrdp_cliprdr::pdu::LockDataId],
        ) {
            self.inner.on_outgoing_locks_expired(clip_data_ids);
        }
        fn now_ms(&self) -> u64 {
            self.inner.now_ms()
        }
    }

    /// 在主线程上创建监听对象，返回交给协议栈的工厂
    fn create_bridge(
        input: ironrdp_client::rdp::RdpInputSender,
        _notice: NoticeSender,
    ) -> Result<Box<dyn CliprdrBackendFactory + Send>, String> {
        if BRIDGE.with(|slot| slot.borrow().is_some()) {
            return Err("本机剪贴板桥已被另一个 RDP 会话占用".to_string());
        }
        // 远端文件要贴进资源管理器需要 OLE（STA 线程）；主线程本来就有消息循环，
        // 这里先补一次 OleInitialize（重复初始化只是引用计数 +1）。
        // SAFETY: 在主线程（GUI 线程）调用；OleInitialize 可重入。
        if let Err(e) = unsafe { OleInitialize(None) } {
            log::warn!("主线程 OLE 初始化失败（远端文件无法粘贴到本机）: {e}");
        }
        let clipboard = WinClipboard::with_file_transfer(RdpClipboardProxy { input }, true)
            .map_err(|e| format!("创建 Windows 剪贴板监听窗口失败: {e}"))?;
        // 本应用窗口在前台时也要把本机剪贴板变化通告给远端：拖放上传就是
        // 「我们的窗口在前台、由本进程写 CF_HDROP」，不开这个会被焦点抑制掉
        // （远端粘贴不到）；远端写进来的内容由上游的 owns_clipboard 挡掉，不会来回弹。
        clipboard.set_announce_while_active(true);
        // 套一层观测后端：只为在 debug 日志里看清回调顺序（不改变行为）
        let factory: Box<dyn CliprdrBackendFactory + Send> = Box::new(ObservedFactory {
            inner: clipboard.backend_factory(),
        });
        BRIDGE.with(|slot| *slot.borrow_mut() = Some(clipboard));
        log::info!("RDP 剪贴板桥已接上（Windows 原生监听窗口，主线程）");
        Ok(factory)
    }

    /// 在主线程创建监听对象，返回交给协议栈的工厂
    ///
    /// 调用方在协议栈线程上调用本函数：内部把真正的创建丢给主线程，再等结果。
    /// 主线程迟迟不响应就放弃剪贴板（不能拖住握手）。
    pub fn attach(
        app: &AppHandle,
        input: ironrdp_client::rdp::RdpInputSender,
        notice: NoticeSender,
    ) -> Result<Box<dyn CliprdrBackendFactory + Send>, String> {
        let (tx, rx) =
            std::sync::mpsc::sync_channel::<Result<Box<dyn CliprdrBackendFactory + Send>, String>>(
                1,
            );
        app.run_on_main_thread(move || {
            let _ = tx.send(create_bridge(input, notice));
        })
        .map_err(|e| format!("投递主线程任务失败: {e}"))?;
        rx.recv_timeout(Duration::from_millis(BRIDGE_TIMEOUT_MS))
            .map_err(|e| format!("等待主线程创建剪贴板桥失败: {e}"))?
    }

    /// Windows 的监听窗口靠消息循环驱动，不需要定时轮询
    pub fn spawn_poller(_app: AppHandle, _stop: Arc<AtomicBool>) {}

    /// 会话结束：在主线程上销毁监听对象
    pub fn detach(app: &AppHandle) {
        let app = app.clone();
        if let Err(e) = app.run_on_main_thread(|| {
            BRIDGE.with(|slot| {
                // 赋 None 触发析构：此刻正是在主线程
                *slot.borrow_mut() = None;
            });
        }) {
            log::warn!("投递主线程任务失败: {e}");
        }
    }
}

/// 其余平台（Linux）：不需要自建剪贴板桥
///
/// 原生后端由 ironrdp-client 自己接，这里只提供空实现，让调用方写平台无关的代码。
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod stub {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use ironrdp_cliprdr::backend::CliprdrBackendFactory;
    use tauri::AppHandle;

    use super::NoticeSender;

    pub fn attach(
        _app: &AppHandle,
        _input: ironrdp_client::rdp::RdpInputSender,
        _notice: NoticeSender,
    ) -> Result<Box<dyn CliprdrBackendFactory + Send>, String> {
        Err("本平台不需要自建剪贴板桥".to_string())
    }

    pub fn spawn_poller(_app: AppHandle, _stop: Arc<AtomicBool>) {}

    pub fn detach(_app: &AppHandle) {}
}

#[cfg(target_os = "macos")]
pub use macos::{attach, detach, spawn_poller};
#[cfg(target_os = "windows")]
pub use windows::{attach, detach, spawn_poller};
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub use stub::{attach, detach, spawn_poller};

/// 剪贴板桥的会话级守护对象
///
/// 会话结束（正常退出、降级重连、握手失败）时自动在主线程上拆桥：
/// `MacClipboard` / `WinClipboard` 的析构要在创建它们的线程上做。
pub struct ClipboardBridge {
    app: tauri::AppHandle,
    stop: Arc<AtomicBool>,
    attached: bool,
}

impl ClipboardBridge {
    /// 建桥 + 起轮询线程，返回（守护对象，交给协议栈的工厂）
    pub fn attach(
        app: &tauri::AppHandle,
        input: ironrdp_client::rdp::RdpInputSender,
        notice: NoticeSender,
    ) -> Result<(Self, Box<dyn CliprdrBackendFactory + Send>), String> {
        let factory = attach(app, input, notice)?;
        let stop = Arc::new(AtomicBool::new(false));
        spawn_poller(app.clone(), stop.clone());
        Ok((
            Self {
                app: app.clone(),
                stop,
                attached: true,
            },
            factory,
        ))
    }

    /// 拆桥（幂等）
    pub fn close(&mut self) {
        if !self.attached {
            return;
        }
        self.attached = false;
        self.stop.store(true, Ordering::SeqCst);
        detach(&self.app);
    }
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        self.close();
    }
}
