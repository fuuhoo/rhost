# 远程桌面（VNC / RDP）设计方案

> description: 目标主机以图形桌面方式连接的会话模型、传输复用（直连 / SSH 跳板链）、VNC 与 RDP 后端选型、原生渲染与输入回传
>
> created: 2026-12-09 17:40:00
>
> updated: 2026-12-13 19:45:00
>
> author: [fubin](https://github.com/fubin)

---

章节目录：1. 设计目标与硬约束 · 2. 对标产品与差距 · 3. 会话模型 · 4. 传输层 · 5. VNC 后端 · 6. RDP 后端（含 6.2 剪贴板与文件传输、通道就绪） · 7. 前端渲染与输入（含 7.4 原生渲染） · 8. 主机模型与凭据 · 9. IPC 协议 · 10. 安全考量 · 11. 测试与验证 · 12. 分期与未覆盖

## 1. 设计目标与硬约束

> scope: 本文覆盖「把一台远端机器的图形桌面连进 Rhost」这条链路：协议无关的桌面会话模型、直连与经 SSH 跳板链两种传输、VNC 后端、RDP 后端（分期）、前端画布渲染与键鼠回传、主机模型与凭据、IPC 协议。
> 边界：不覆盖远程打印、摄像头/麦克风重定向、串口重定向、多显示器布局、RDP 音频、磁盘/设备重定向、企业证书与 AVD/Entra 登录流。
> 术语约定：界面文案称「**桌面**」（会话类型）与「**远程桌面**」（功能总称）；代码标识符沿用英文 `desktop`（`ssh/desktop/`、`stores/desktop.ts`、`DesktopPane.vue`）。
> 关联代码：新增 `src-tauri/src/desktop/{mod.rs,vnc.rs,rdp.rs,manager.rs}`、`frontend/src/stores/desktop.ts`、`frontend/src/components/wb/DesktopPane.vue`；改 `src-tauri/src/{ipc.rs,store.rs}`、`src-tauri/src/ssh/{frame.rs,session.rs}`、`frontend/src/{stores/session.ts,stores/hosts.ts,views/Workbench.vue,components/NewConnectionModal.vue}`。

| 目标 | 量化口径 |
|---|---|
| 连接方式 | 直连 TCP；或经 SSH（跳板链）打开的通道，与已有跳板路由同一套链路 |
| 画面传输 | 增量脏矩形：一帧只带变化区域，1080p 全屏变化约 8MB，普通交互仅几十 KB |
| 输入延迟 | 键鼠事件本地即刻回传后端，不排队合并 |
| 协议覆盖 | VNC：RFB 3.3/3.7/3.8、None 与 VNC 认证、Tight/ZRLE/Raw/CopyRect；RDP：TLS/NLA 下的传统位图更新 |
| 依赖 | 纯 Rust 依赖，不引入 C/C++ 编译（openh264 不进默认构建） |
| 许可 | 依赖均为 MIT/Apache-2.0，与本项目 MIT 兼容 |

## 2. 对标产品与差距

motty 的远程桌面是一整套子系统：协议无关的 `internal/desktop`（帧 / 指针 / 键盘 / 剪贴板抽象）+ 两个后端（`internal/rfb` 6500 行纯 Go 手写 RFB；RDP 是 gopher-rdp 的 fork，37k 行）+ 工作台一整套 UI（缩放、全屏、焦点捕获、状态栏、RTT、多显示器、音频、剪贴板文件传输）。

Rhost 的取舍：**借它的分层，不搬它的体量**。Go 生态里没有可用的 RDP 客户端库（motty 只能 fork），Rust 生态反而有现成的纯 Rust 实现，因此后端从「自研协议栈」改为「协议栈用成熟 crate，Rhost 只写会话模型与渲染」。

明确不做的（motty 有、Rhost 不做）：多显示器布局、RDP 音频与麦克风、RDP RTT 显示、H.264 图形通道（首版）、RA2/RA256 加密、RDP 网关与 Entra 登录。

Apple Remote Desktop 认证（§5）一开始也列在「不做」里：它要自己实现 DH + AES 凭据加密。后来发现 Rust 生态的 `vnc-rs` 已内置同一套流程，且线格式与 motty 的 Go 实现逐字节一致，于是直接接上——这是「用成熟 crate 换掉自研工作量」的又一处例子。

## 3. 会话模型

协议无关层（`desktop/mod.rs`），对应 motty 的 `internal/desktop`：

```rust
/// 一帧画面：BGRA 像素 + 脏矩形列表
pub struct DesktopFrame {
    pub width: u16,
    pub height: u16,
    pix: Vec<u8>,        // width*height*4，行紧排
    dirty: Vec<Rect>,    // 变化的矩形
}
```

- 脏矩形上限 16 条：超过则合并为包围盒（与 motty 的 `maxDirty` 同策略），避免小碎更新把列表撑爆；
- 像素统一 BGRA：VNC 请求 32 位真彩色，服务端不再做格式转换；RDP 侧同理按 32 位解码；
- 解码器直接写进帧缓冲（VNC），RDP 后端只持有脏矩形列表（画面由协议栈自己持有），两者最终都产出同一份「矩形 + 像素」。

会话接口：

```rust
pub trait DesktopSession: Send + Sync {
    fn info(&self) -> DesktopInfo;              // 协议名、远端名、是否加密
    fn size(&self) -> (u16, u16);
    fn send_input(&self, ev: DesktopInput) -> Result<(), String>;
    fn set_clipboard(&self, text: &str) -> Result<(), String>;
    fn close(&self);
}
```

输入事件（前端 → 后端）：

| 事件 | 载荷 | 备注 |
|---|---|---|
| `Pointer` | x, y, buttons | buttons 位掩码：左 1 / 中 2 / 右 4 |
| `Wheel` | x, y, dx, dy | 整格滚动 |
| `Key` | keysym, down | X11 keysym（RFC 6143） |
| `Text` | 文本 | 输入法提交的字符（不经过按键映射） |

## 4. 传输层

桌面连接需要一条到目标端口的字节流。Rhost 已有两条现成的路：

1. **直连**：`TcpStream` 直连目标端口；
2. **经 SSH**：走已有的跳板链（`jump::resolve_chain` → `ssh/session.rs` 的多跳建连），在最后一跳上开 `direct-tcpip` 通道到桌面端口；跳板机只给 shell 时仍可用 `ssh/relay.rs` 的终端中继。

这与 motty 的「Connect through SSH」和「跳板路由也能到桌面」是同一套语义，只是 Rhost 的跳板链已经实现，桌面连接直接复用。

关键实现约束：russh 的 `ChannelStream<client::Msg>` 满足 `AsyncRead + AsyncWrite + Unpin + Send + Sync`（已用编译期断言验证），可直接交给 `vnc-rs` 这类要求 `Sync` 的协议引擎，无需额外包装。

## 5. VNC 后端

选型：`vnc-rs` 0.6.1（HsuJv，MIT/Apache-2.0，tokio 异步，2.6M 下载）。

- 形态是「协议引擎」：`poll_event()` 出 `VncEvent`（`RawImage` / `Copy` / `SetResolution` / `Text` / `Bell` / `SetCursor`），`input(X11Event)` 进指针、按键、剪贴板——正合「后端解码、前端渲染」的分工；
- 认证：None 与 VNC Authentication（DES，密码 ≤8 字符）；不支持 RA2/RA256/VeNCrypt；
- **Apple Remote Desktop（安全类型 30）**：macOS 屏幕共享/远程管理用的账号+口令认证。服务端版本串是非标准的 `RFB 003.889`，握手走 3.8 的安全类型协商，服务端给出 DH 参数，客户端用 MD5(共享密钥) 派生 AES-128 密钥，把「账号、口令各 64 字节、NUL 结尾」的明文块 AES-128-ECB 加密后发出，再附上自己的公钥。`vnc-rs` 的实现与 motty 的 Go 版线格式逐字节一致。账号取连接里的用户名——macOS 允许用**账号全名**登录（本机记录名 `cw`、全名 `fhb`，屏幕共享用全名即可），所以连本机屏幕共享不需要另开 VNC 密码。服务端不提供该类型时自动回退 None/VNC 认证，普通 VNC 服务器不受影响；
- 编码：Tight、ZRLE、Raw、CopyRect；TRLE 未验证，Hextile/RRE 不实现（RFC 已标为过时）；
- 事件映射：`RawImage` → 帧缓冲对应矩形置脏；`Copy` → 帧缓冲内搬移并把目标矩形置脏；`SetResolution` → 重建帧缓冲并整帧置脏；`Text` → 远端剪贴板，回传前端。

键位映射：浏览器 `KeyboardEvent` → X11 keysym，映射表在 `desktop/keysym.rs`（对标 motty 的 `internal/desktop/vnc/keysym.go`）。

## 6. RDP 后端

选型：`ironrdp-client` 0.1.0（Devolutions，MIT/Apache-2.0）。

- 形态是「可嵌入客户端引擎」：library-only、winit-agnostic，输出事件走 `tokio::sync::mpsc::Sender<RdpOutputEvent>`，正是 Tauri 后端需要的形状；
- 覆盖：TLS、NLA/CredSSP、传统位图更新（RLE / Planar / NSCodec）、键盘与指针输入、剪贴板（`ironrdp-cliprdr` 可选特性）、显示控制通道（分辨率跟随面板）；
- H.264 图形通道：motty 走操作系统解码器（VideoToolbox / Media Foundation），Rhost 的等价做法是用 `ConfigBuilder::with_h264_decoder` 注入自写的平台解码器；首版不做（默认不开 graphics pipeline，Windows 服务端回落到传统位图，够用且不引 C++ 依赖）。

### 6.1 RDP 实现要点

- 后端：`ironrdp-client`（library-only、winit 无关，输出事件走 mpsc）。握手用
  TLS + NLA（CredSSP），画面走 `DesktopUpdate` 事件——「变化区域 + 该区域像素」
  （0x00RRGGBB），与 Rhost 的脏矩形模型一一对应，转成 BGRA 后按帧下发；
- 客户端身份（build / dir / name / platform）协议栈要求必填，照填即可；
- 客户端的 future **不是 Send**（内部跨 await 持有非 Send 状态），因此放进
  独立线程 + 自己的运行时，而不是 `tokio::spawn`；
- 输入：指针与滚轮走 fast-path 鼠标事件；**键盘一律走扫描码**（PC/AT set-1），
  物理键取自浏览器的 `KeyboardEvent.code`（`KeyA` / `ShiftLeft`），
  字符取自 `KeyboardEvent.key`；
  - **不能只用 Unicode 键盘事件**：Windows 侧的 RDP 服务端基本不处理它
    （motty 的设计文档也记着「忽略 Unicode 事件的应用只会显示一部分字符」），
    表现为远端输入框打不进字——与真实 RDP 客户端（mstsc）一致，键盘必须发扫描码；
  - 扫描码按 **QWERTY 键盘位置**排布（Q=0x10、Z=0x2C、B=0x30），不是字母序，
    写错会打成别的字母（单测逐个校验）；
  - **可打印字符按「字符」查 US 布局**（对齐 motty 的 `runeCode`）：本机布局与
    远端不一致时（本机德语、远端美式），按物理键发会被远端按自己的布局解释成
    别的字符；按字符发则始终打出用户真正输入的那个字符。需要 Shift 的字符
    （`!` / `A`）在远端没按住 Shift 时补一个 Shift 的按下/抬起；
  - 物理键不认识时才退回 Unicode 事件；**输入法提交 / 粘贴的文本同理**：
    ASCII 与控制字符（换行、制表、退格）先映射成 US 布局扫描码逐字符按下/抬起，
    只有非 ASCII（中文等）才退回 Unicode 事件。否则中文系统下所有按键都经 IME
    提交，Unicode 事件被 Windows 服务端忽略，表现为键盘完全不通。
- **限制**：客户端引擎自己拨号（目的地只能是 TCP），因此 **RDP 暂不支持经跳板机
  连接**；要走 SSH 通道需改用底层 `ironrdp-session` + `ironrdp-connector` 自行
  组装（连接器支持手工传入字节流），工作量另计。

### 6.2 剪贴板与文件传输（CLIPRDR 胶水层）

`ironrdp-client` 自带剪贴板后端，但三平台待遇不同：Windows 用 `WinClipboard`（带文件传输）、Linux 用 `LinuxClipboard`、macOS 落到空实现的 `StubClipboard`——macOS 上剪贴板与文件传输原本都不通。

Windows 侧同样要自建一层桥（`clipboard.rs` 的 `windows` 模块），原因与 macOS 不同：上游是在 `RdpClient::run()` 里建的 `WinClipboard`，而我们的 RDP 协议栈跑在一根独立的会话线程上——**没有 Windows 消息循环**，且是 MTA。`WinClipboard` 靠一个隐藏监听窗口（`AddClipboardFormatListener`）收 `WM_CLIPBOARDUPDATE` 与后端回调事件；消息没人抽，剪贴板就整个哑掉（表现是「远端复制文字，本机剪贴板里没有」，文件也传不了；日志里还能看到 `Clipboard thread is not a single-threaded apartment` 的 MTA 警告）。因此照官方 `ironrdp-viewer` 的做法：在**主线程**（Tauri 的消息循环线程）`OleInitialize` + `WinClipboard::with_file_transfer`，打开 `announce_while_active(true)`（否则本应用窗口在前台时，拖放上传写的 `CF_HDROP` 会被焦点抑制、不通告给远端；远端写进来的内容由上游的 `owns_clipboard` 挡掉，不会来回弹），再把 `backend_factory()` 经 `with_cliprdr_backend_factory` 交给客户端（客户端就不再在自己那条线程上建）。监听窗口靠主线程的消息循环驱动，不需要轮询；重连（换尺寸/降级）时与 macOS 一样拆桥重建。

macOS 侧的做法是自己接 `ironrdp-cliprdr-native` 的 `MacClipboard`（`src-tauri/src/desktop/clipboard.rs`），它有两个硬约束决定了整个实现形状：

- `NSPasteboard` 只能在**主线程**用：`MacClipboard::new` 在非主线程直接 panic，轮询与析构也必须在同一线程；
- `MacClipboard` 不是 `Send`，塞不进 Tauri 的命令 future 或后台任务。

因此：**主线程用 `thread_local` 持有桥，协议栈线程用 `AppHandle::run_on_main_thread` 驱动它**——建桥、轮询、析构都发生在主线程，只有「往协议栈投递 CLIPRDR 消息」留在协议栈线程。轮询节奏自适应：有传输在跑时 16ms 一次，空闲时 200ms 一次（文件是按块下来的，轮询太慢会拖住速度）。

文件传输走**系统剪贴板**，与 Windows RDP 的行为一致：

- 远端复制文件 → 远端发来文件列表 → 桥在本机剪贴板上发布稀疏占位（`NSFilePresenter` + `NSFileCoordinator`），访达真正粘贴时才去远端取字节；
- 本机复制文件 → 桥把文件清单（`FileGroupDescriptorW`）发给远端，远端粘贴时反过来向本机要字节。

本机的「送出」因此改成写**本机系统剪贴板**：文本、图片、文件三种内容共用同一条通路，行为才一致（文本进本机剪贴板 → 桥侦测到变化 → 推给远端）。

两条上游带来的限制：macOS 后端用**进程级单槽**投递文件读取请求，同一时刻只能有一个剪贴板桥（第二个 RDP 会话拿不到剪贴板，会记日志说明）；服务端不支持 CLIPRDR 通道时自动降级（关掉剪贴板重连一次），不把会话判死。

远端发来文件时，桥会在系统临时目录（`ironrdp-cliprdr/recv-<pid>-<时间戳>/`）建好占位文件，后端据此把文件名经新帧类型 `0x10 DesktopClipboardFiles` 推给前端，提示「文件已就位，在访达中按 ⌘V 即可保存」。

#### 通道就绪：最容易踩的坑

上游把「通道就绪」定义为**远端接受了我们的格式清单**（收到 `FormatListResponse::Ok` 才置为 Ready），而 Capabilities 与临时目录是跟着**第一次** `initiate_copy` 一起发出去的。这两条规则叠在一起会锁死通道：

- 第一次通告若走文本/图片通路 → 正常。初始化阶段发出去的那条格式清单就带着 Capabilities 与临时目录，远端回应后通道就绪；
- 第一次通告若走文件通路 → `initiate_file_copy` 要求通道已就绪，这条通告会被直接丢掉；而 Capabilities 与临时目录又只跟着 `initiate_copy` 走，于是通道永远不就绪——本机文件推不出去、远端文件也拉不下来（两条路一起哑掉）。

解法两条：

1. **通道未就绪时先「带通道」**：发一条格式清单把通道带起来（这条会带着 Capabilities 与临时目录发出去），真正的内容等就绪后再发。文件清单与「向远端请求格式」的请求都先存进共享状态，就绪后统一补发；
2. **用上游的 `on_format_list_response` 拿确证**：上游处理 `FormatListResponse` 时先把通道置为就绪，再回调后端，所以这个回调既是「就绪了」的信号，也是「远端收下了」的凭据。为此在原生后端外面包一层 `ObservedBackend`（只多转发这一个回调，其余原样透传）。远端对我们发出的每一条格式清单都会回应一条、顺序一一对应，所以「第几条发出的」就能对上「第几条回应」——文件清单是否被接受是确定的，不用靠固定节奏盲补发。

没有第 2 条时只能按固定间隔盲补发，既慢（要等够久才敢发）又不准（补发次数与提示措辞都对不上实际）。有了它之后：通道就绪由远端回应驱动，文件清单确认收到才作废，没收到才按节奏补发（上限若干次后放弃并提示「再复制一次内容即可」）。

## 7. 前端渲染与输入

新增 `DesktopPane.vue`：每个桌面会话一个 `<canvas>`。

- 渲染：后端帧到达 → 按脏矩形累积进 `ImageData` 缓冲，再整幅贴到画布（线路上只传变化区域，不整帧重传）；
- 缩放：默认「适应窗口」，另有「1:1」；按 `devicePixelRatio` 处理，避免高分屏发虚；
- 输入：画布获得焦点后捕获 `keydown`/`keyup`/`mousemove`/`mousedown`/`mouseup`/`wheel`，转成桌面事件回传后端；
- 焦点：画布聚焦时终端快捷键失效（与 motty 的焦点捕获同义），用 `Ctrl+Alt+G` 释放键盘；
- 工具条：缩放模式、全屏、剪贴板开关、断开（放在画布上方浮层，不遮挡远端任务栏）。

工作台按活动会话的 `connType` 分派渲染器（SSH → `TerminalPane`，VNC/RDP → `DesktopPane`），两者共用同一个会话标签栏。

### 7.1 增量收帧 + 合帧呈现：对齐 motty 的 Present 模型

远端建连后不是「一帧全屏」到达的：RDP 图形通道（`ironrdp` 的 `DesktopUpdate`）
先给一张全屏帧，随后把画面按 **64×64 的小块**陆续送来——实测一台
1280×800 的 Windows 主机在 ~760ms 内来了 400 帧。若每帧都把整屏（4MB）拷进
画布，主线程会被打满，画面追不上，用户看到的就是「半张底 + 后面才是完整桌面」。

按 motty（`internal/desktop/frame.go` + `Present`）的做法分两层处理：

- **线路上增量**：后端只在变化区域上累积画面，帧里带脏矩形列表；前端把矩形逐个
  写进远端原生分辨率的 `ImageData` 缓冲；
- **呈现上合帧**：每来一帧只登记一次重绘请求，`requestAnimationFrame` 里最多画
  一次，永远画的是最新缓冲。初始那 400 帧小块因此只花掉几次整屏贴图，而不是 400 次；
- **上屏整幅贴**：离屏画布整幅 `putImageData`，再整幅 `drawImage` 到可见画布。脏矩形
  上屏要把远端坐标换算过当前的缩放与居中偏移，画布尺寸或缩放模式在「收帧」和「上屏」
  之间变过一次，那些矩形就贴到错位的地方、留下没刷到的旧区域；整幅只是一趟 GPU 拷贝，
  比漏刷一次便宜。`putImageData` 也不用脏矩形重载——各 WebKit 对 `dirtyX/dirtyY`
  的语义不一致，有的会忽略它们从原点取，导致局部错位。

### 7.2 断线不留「假活画面」

会话断开（服务端踢下线、用户断开）后画布仍留着最后一帧，看着像还在连着。
现在断线即清空画布，并在画面中央标出断开原因；标签页与状态栏同步显示「已断开」。

### 7.3 右键不留「蓝色半透明层」

在远端桌面上右键，整个画面会蒙一层均匀的淡蓝，点一下别处又好了。这不是解码或
配色问题：`<canvas>` 是替换元素，macOS 上的 WebKit 会把右键当成「选中这个对象」，
选区恰好铺满画布，于是给画布盖上半透明的选区高亮色——画面数据全对，只是被遮住了。
`mousedown` 里 `preventDefault()` 拦不住这种选区（与 `WbTabs.vue` 里标签右键的
同一坑）。两层处理：画布 `user-select: none`（压根不允许选中），`contextmenu`
里再 `removeAllRanges()` 兜底。

### 7.4 原生渲染：画面直接画进平台原生子视图

画布渲染（7.1、7.3）解决了「追不上」的问题，但没解决「显示效果不好看」：
画面仍然要穿过 WebView——后端编码 → IPC → JS 解码成 `ImageData` → 整幅
`putImageData` → 画布缩放贴图。每帧的代价是：整屏 RGBA 走一次 IPC、JS 侧再
整屏拷一次、缩放全在软件里做；鼠标每动一下还要一次 `invoke` 往返。

原生渲染把「上屏」这一段整个搬到平台原生子视图：**后端帧直接进原生绘制**，
不进 WebView。视图挂在主窗口的 webview 之上（macOS 是 contentView 的兄弟
NSView，Windows 是 webview 容器之上的子窗口，Linux 是 GtkOverlay 的覆盖层），
画面矩形由前端上报（画布在视口里的位置），键盘仍走前端。

| | 画布渲染 | 原生渲染 |
|---|---|---|
| 画面链路 | 后端 → IPC → JS `ImageData` → 画布 | 后端 → 原生视图（不过 IPC） |
| 每帧代价 | 整屏拷贝 ×2 + 软件缩放 | 平台绘制一次（macOS 走 GPU 合成） |
| 鼠标 | 每事件一次 `invoke` 往返 | 平台事件直送会话句柄（不过 IPC） |
| 键盘 | 前端 → IPC | 前端 → IPC（不变：原生层不抢焦点，输入法组合照旧） |
| 缩放 | 画布 `drawImage`（软件） | 平台缩放（macOS 由 CoreAnimation 缩放） |

三平台各自一份实现，接口一致（建视图 → 改几何 → 提交帧 → 关闭）：

- **macOS**：`NSView` + `CALayer`，画面转成 `CGImage`（BGRA + `ByteOrder32Little`）
  贴进 layer，缩放交给 CoreAnimation；鼠标用 `NSEvent` 本地监视器拦下画面区域内的
  事件并吞掉（画面之外照旧放给 webview）；
- **Windows**：自绘子窗口（`WS_EX_NOACTIVATE`，不抢焦点），画面进 DIB section，
  上屏用 `StretchDIBits`（`HALFTONE` 平滑缩放）；滚轮按 Windows 的规矩只发给
  焦点窗口（webview），因此那一档滚轮仍由前端补发；
- **Linux**：把 webview 挪进 `GtkOverlay`，绘制区作为覆盖层用 cairo 贴画面
  （`FORMAT_RGB24` 与本地缓冲的字节序一致，不用转通道）。

配套改动与取舍：

- 协议后端平时只发「变化区域」，新挂上来的视图手上是空的——挂载时用会话里的
  **整帧快照**打底（`DesktopSession::snapshot()`），否则只剩一块黑屏；
- 工具条从「浮在画面上方」改成**独立一行**：原生视图盖在画面上，会挡住浮在
  画面上的控件；工具条上的下拉菜单（画质 / 分辨率）同样改成**工具条下方的
  选项行**：浮在画面矩形上的浮层既会被画面盖住，原生层还会吞掉画面矩形内的
  鼠标事件，浮层根本收不到点击；选项行落在画面矩形之外，永远可见可点，
  代价是画面区让出这一行高度（画面区尺寸变了，原生视图几何会跟着更新）；
- **画面矩形由前端上报，后端不再另算一套缩放**：上报的矩形就是画面矩形（前端画布
  元素就是画面本身），后端的缩放比由矩形反推。两边共用同一个矩形，画面位置与
  鼠标坐标换算才不会各算各的；
- **1:1 的画面比窗口大时退回适应窗口**：画面一旦超出画面区，原生视图（webview 之上的
  兄弟视图）就会盖住工具条与工具条面板，前端画布也会溢出画面区——两层都会糊到
  面板上。画面区另加 `overflow: hidden`，远端画面再也越不出画面区；
- **浮层让位**：原生视图压着画面时，网页浮层（右键菜单、快速连接等模态框）
  既被画面盖住、又收不到点击——原生层会吞掉画面矩形内的鼠标事件。页面上一旦
  出现遮罩（`.mask show`）或菜单（`.ctx-menu`），前端就让原生视图**退场**：
  后端把画布矩形置零 → 隐藏视图并放行鼠标事件；退场前把最后一帧送回前端画到
  画布上，画面位置留一张静止画面，不至于空白；浮层消失后按上报的矩形复位。
  探测用 DOM 观察器（全应用统一遮罩类），新加弹窗不用记得登记；
- 挂不上原生视图时（`desktop_view_attach` 报错）自动回退到画布渲染，两条路并存；
- 本机光标仍是系统光标（未做隐藏），远端自绘的指针形状照旧叠在画面上。

### 7.5 标签页管理：桌面会话与终端会话同处一条标签栏

远程桌面会话与 SSH 会话共用同一个会话列表、同一条标签栏，工作区里两者互斥
渲染（`views/Workbench.vue`：终端面板与桌面面板按活动会话的 `connType` 二选一）。
所以桌面会话占的就是终端那块位置，标签栏常驻，多个标签随时切。

早期版本有两档「画面优先」的布局，**都已经去掉**：

- **连上 RDP 自动铺满**（`setDesktopFullscreen(true)`，顺带隐藏标签栏、主机面板
  与状态栏）：桌面会话反而成了关不掉的死角——切不了标签、重命名不了、也关不掉；
- **「铺满」中间态**（窗口不动，只把外壳全藏起来给画面腾地方）：同样会藏掉
  标签栏，且没有退路。

现在桌面会话与 SSH 会话完全一样：标签栏可见、可切、可关、可改名。
工具条上的**「全屏」= 整个应用窗口全屏**（Tauri 原生窗口全屏，F11 退出），
界面布局不变，标签栏照常在。

另在桌面工具条上加一个**「标签页」入口**，展开一条与标签栏同款的标签条
（`DesktopTabStrip.vue`），让这些操作在桌面视图里就近可达：

- 点标签 = 切换会话（SSH 与桌面会话都能切）；
- 双击名称 = 就地重命名（与标签栏同一套 inline 编辑交互）；
- 标签右侧 × = 关闭该标签（走同一条 `closeSession` 清理路径）；
- 每个标签带协议角标（SSH / RDP / VNC / SFTP），桌面标签与终端标签一眼分得开。

摆在画面区上方而不是浮在画面上，原因与 §7.4 的选项行一致：原生视图
盖在画面矩形上，浮层既会被盖住、又收不到鼠标事件。代价是画面区让出这一行
高度（画面按「适应窗口」缩小一点）。

不做 motty 的「把标签拖到新窗口」（跨窗口工作台）：Rhost 的会话归属、帧通道
与原生视图都绑在主窗口上，跨窗口要重做这几层的架构。

### 7.6 悬浮工具条（HUD 带）、帧率角标与全屏

桌面工具条（「断开」那一行）不再单独占一行，而是**浮在画面区顶部**：默认收起，
鼠标靠近顶部唤出，可以**钉住**常驻。

**为什么工具条不能压在画面上**：原生渲染视图是 webview 的兄弟视图且盖在其上
（§7.4），画面矩形里的网页元素既会被画面盖住、又收不到点击。因此画面区顶部
**让出一条 HUD 带**（工具条与帧率角标都住在这一条里），画面从这条带下方开始：

- HUD 高度固定 30px，由 `ResizeObserver` 量出（`observeHud`），画面让出的高度就取它；
- 画面映射（`computeViewMap`）按「画面区高度 − HUD 带高度」算缩放与居中，
  后端几何又由上报矩形反推，两边自然一致；
- 收起时 HUD 只做透明度与位移淡出，**位置不动**——画面不因工具条显隐而跳动。

代价是顶部少 30px 画面高度；换来工具条**永远可见可点**，且实时画面不用为它
让位冻结（不必在工具条出现时暂停画面）。

**帧率角标**：画面左上角常驻一块角标，显示客户端每秒上屏多少帧（默认打开，
工具条里可关）。后端在协议后端吐帧处统计（`desktop/stats.rs`，每秒结算一次），
命令 `desktop_stats` 按需读取。统计口径是「远端每秒重绘多少次」，**不是显示器
刷新率**：画面持续变化时是 30~60，画面静止时没有新帧，角标显示「静止」。详见
[远程桌面画面流畅性优化](./remote-desktop-performance-design.md)。

**全屏**：整个应用窗口全屏、**且活动会话是远程桌面**时，**标题栏与标签栏一起隐藏**
（画面占满整屏）。退路有两条：F11，以及悬浮工具条上的「退出全屏」按钮。
原生窗口的全屏状态与界面状态用 `initFullscreenWatcher()` 对齐——用户用系统手势
（macOS 的 Esc、绿绿灯）退出全屏时不经过我们的按钮，界面状态必须跟着真实窗口
状态走，否则会出现「窗口已退出全屏、标题栏标签栏还藏着」的退路死角。

**为什么判定要连会话类型一起看**：窗口全屏与会话类型无关（macOS 的绿绿灯、系统
手势在任何会话里都能进全屏），但**退路是桌面会话独有的**——悬浮工具条住在
`DesktopPane` 里，F11 的处理也只在那里。早期实现只看窗口全屏状态，于是 SSH 会话
一进全屏就把标题栏与标签栏一起藏掉：工具箱（Docker / 防火墙 / 端口 / 网络…）和
标签栏都够不到，应用内没有任何退路。现在由 `hideChromeWhenFullscreen`
（`stores/session.ts`，即「窗口全屏 且 活动会话是 VNC/RDP」）决定：终端会话全屏
保留标题栏与标签栏。

## 8. 主机模型与凭据

- `StoredHost.conn_type` 扩展：`"ssh"` | `"vnc"` | `"rdp"`（其余字段复用：地址、端口、账号、标签、分组）；
- 端口默认：VNC 5900、RDP 3389；
- 凭据：VNC 密码与 RDP 账号口令走既有钥匙串 / 弹框通道（与 SSH 密码同一条路），不落主机文件；
- 连接表单加「协议」下拉，选中 VNC/RDP 时隐藏 SSH 专属字段（私钥、保活时长等），显示端口与密码。

## 9. IPC 协议

| 命令 | 入参 | 出参 | 说明 |
|---|---|---|---|
| `connect_desktop` | `hostId` / 直连参数、协议、凭据 | `{ backendId }` + `Channel<Vec<u8>>` | 建立桌面会话，帧经通道推给前端 |
| `desktop_input` | `backendId`、事件 JSON | — | 前端回传键鼠事件 |
| `desktop_set_clipboard` | `backendId`、文本 | — | 本地 → 远端剪贴板：RDP 写入**本机**剪贴板（由桥推给远端，见 §6.2），VNC 走模拟粘贴 |
| `desktop_disconnect` | `backendId` | — | 关闭会话 |

二进制帧（沿用 `ssh/frame.rs` 的 1 字节类型 + 4 字节长度）：

| 帧类型 | payload |
|---|---|
| `0x0B Desktop` | `[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16×4` + BGRA 像素 |
| `0x0C DesktopInfo` | JSON `{protocol, name, encrypted, width, height}` |
| `0x0D DesktopClipboard` | UTF-8 文本（远端 → 本地） |

## 10. 安全考量

- **VNC 认证很弱**：DES、密码最多 8 字符、challenge 明文过网。界面上必须标注「未加密」，并推荐经 SSH 通道连接；
- **RDP 证书**：首版沿用 ironrdp 的默认（不校验证书），界面须提示；后续引入证书指纹固定（对标 motty 的 pin store）；
- **凭据不落盘**：VNC/RDP 口令走钥匙串或临时弹框；
- **传输优先**：能走 SSH 跳板链时不直连，避免桌面流量裸奔。

## 11. 测试与验证

- Rust 单测：帧编码（矩形列表、像素布局）、键位映射（常见键 + 修饰键）、脏矩形合并；
- 端到端：容器内 `Xvfb + x11vnc` 起一台 VNC 服务器，走直连与经 SSH 跳板链两条路径，验证画面尺寸、增量更新、键鼠回传与剪贴板；
- 手工：应用内连接 VNC 服务器，检查缩放、全屏、快捷键释放与断线重连提示。

## 12. 实现要点（阶段一）

### 12.1 RFB 是请求驱动的

连上不等于有画面：RFB 的服务端只在客户端「要」的时候才发画面。客户端必须
主动发 `FramebufferUpdateRequest`——连上先要一帧，之后按批次续要：服务端一次
回应可能拆成几百块 128×64 瓦片连续到达，后端先把它们都写进帧缓冲、等这批
静默（`REFRESH_QUIET`=3ms）后才发一次增量请求，并由 250ms 起、最长 1s 的
指数退避兜底（阻塞式服务端会挂起请求直到画面变化）；用户键鼠输入会立即触发
刷新（受 16ms 最小间隔限速）。事件循环在瓦片突发期用 `yield_now` 紧贴引擎的
2 槽输出通道，避免解码线程被堵住；出帧与 RDP 共用 `pacing::Batch` 两档合并，
整屏碎块拼成整帧投递，而不是逐块刷。少了刷新请求，握手成功但画面永远空白。

### 12.2 帧格式

`0x0B Desktop` 的 payload：`[w:u16][h:u16][rects:u16]` + 每矩形
`(x,y,w,h):u16` + 各矩形的 BGRA 像素（行紧排）。前端把矩形逐行贴进
`ImageData`，再整幅贴到画布（画布按 `devicePixelRatio` 与缩放模式计算
绘制矩形，鼠标坐标用同一组参数反算，保证点哪就是哪）。

### 12.3 传输与凭据

- 直连：TCP 连 `host:port`；
- 经跳板路由：目标主机的跳板链连到最后一跳，从那里开 `direct-tcpip` 通道到
  桌面地址（链上每一跳仍各自认证与校验主机密钥，跳板机只给 shell 时走终端中继）；
- 口令：与 SSH 密码同一条路（钥匙串 → 弹框 → 回写），不落主机文件。

### 12.4 颜色通道

帧缓冲统一 **RGBA**：前端的 `ImageData` 就是 RGBA，贴图时不必再换。
VNC 的线路格式是 BGRA、RDP 是 0x00RRGGBB，都由各自后端转成 RGBA 再下发
（VNC 在 `bgra_to_rgba` 里交换蓝红；RDP 在 `to_rgba` 里按位取 R/G/B）。
不统一就会整幅红蓝颠倒——用户一眼看出「蓝色变成别的颜色」。

### 12.5 键位

前端回传浏览器 `KeyboardEvent.key`（不是键码），后端统一映射到 X11 keysym
（`desktop/keysym.rs`，带单测）：命名键取标准键码，单字符取码点
（Latin-1 与 Unicode 一致，更高的码点用 `0x01000000 + cp`）。

### 12.5 已验证

- 单测：帧编码、脏矩形合并、画面搬移、键位映射、按钮掩码（`cargo test --lib`）；
- 端到端（`tests/desktop_vnc_e2e.rs`）：对真实 VNC 服务器（容器内 Xvfb +
  x11vnc）完成握手、拿到画面尺寸与脏矩形；服务器不可用时自动跳过；
- 端到端（`tests/desktop_rdp_e2e.rs`）：对真实 RDP 服务器（容器内 xrdp +
  Xvfb + x11vnc，自签证书 + TLS/NLA）完成握手并拿到 1280x800 的画面帧；
- 手工：应用内连接该服务器，画面正常刷新，键鼠事件送达远端终端
  （远端执行了输入的命令）；RDP 会话同样在画布上渲染（xrdp 的登录窗口按原尺寸
  出现在画布中）。

## 13. RDP 画质与缩放设置（对标 motty 的「画质与带宽」）

设置放在**连接表单**里（新建/编辑 RDP 主机时可见），按主机存进
`StoredHost.extra`，连接时随 `connect_desktop` 下发：

| 设置 | 取值 | 落到 | 说明 |
|---|---|---|---|
| 颜色深度 | 32 / 16 / 8 位 | `with_color_depth` | 越低越省带宽；RDP 侧由服务端与协议栈协商 |
| 画质 | 高清 / 均衡 | `with_lossy_compression` | 均衡=开启有损压缩：带宽省、画质略损 |
| 远端缩放 | 100% / 匹配显示器 | `with_device_scale_factor` | 匹配显示器时传本机显示缩放（Retina 为 200），文字最清晰 |
| 远端分辨率 | 固定 / 跟随窗口 | `RdpInputEvent::Resize` | 跟随窗口：面板尺寸变化时经 display control 通道请求远端改分辨率 |
| 共享剪贴板 | 开 / 关 | `with_clipboard` | **握手参数**：决定建不建 CLIPRDR 通道，改后要重连才生效 |
| 显示链路延迟 | 开 / 关 | 服务端自报 RTT | 画面右上角显示 RTT |
| 全屏铺多屏 | 开 / 关 | `RdpInputEvent::MonitorLayout` | 进系统全屏时把远端铺到本机全部显示器 |

> 这三个开关是**握手参数**，只能在建连时生效，改完必须重连。UI 在连接表单的
> 「剪贴板与联动」分组里。

### 13.1 与 motty 对齐的补充能力

| motty 能力 | 我们的实现 | 备注 |
|---|---|---|
| 剪贴板双向（文本） | ✅ CLIPRDR 通道，按主机开关 | 服务端不支持该通道时**自动降级**（关掉剪贴板重连一次），不把会话判死 |
| 显示网络延迟（RTT） | ✅ 服务端自报的 MS-RDPBCGR 网络特征 | 服务端不上报时不显示（motty 同样显示「RTT —」） |
| 远端鼠标指针形状 | ✅ `PointerBitmap` 事件 → 画布 CSS 光标 / Windows 原生 `HCURSOR` | 远端隐藏指针时本机也不显示；原生视图盖住画布后必须由它自己设系统光标（见《画面流畅性》§15） |
| 中文输入法 | ✅ 画布旁挂透明输入框接 IME 组合 | 画布不是输入框，浏览器无法在其中做 IME 组合 |
| 会话结束提示 | ✅ 桌面会话结束发 Exit 帧 | 此前只会留一片黑画面 |

### 13.2 交互部分与 motty 的逐项核对

| 交互项 | motty | Rhost | 备注 |
|---|---|---|---|
| 指针按下/抬起沿 | ✅ | ✅ | RDP 必须带 `DOWN` 沿；只发「按住哪些键」服务端识别不出单击与双击 |
| 双击 | ✅ | ✅ | 双击由服务端按两次按下沿判定，客户端只需如实发沿 |
| 滚轮 | ✅（按格） | ✅ | RDP 用「滚轮按钮的按下+抬起」一对 |
| 键盘 | ✅（PC/AT set-1 扫描码，扩展键加 0xE000） | ✅ | 扩展键用 fast-path 的 `EXTENDED` 标志表达，等价 |
| 按住连发 | ✅（RDP 服务端不自动重复，客户端补发） | ✅ | 浏览器的 keydown 重复事件逐个转发 |
| 失焦释放按键 | ✅（窗口失焦先松开所有按住的键） | ✅ | 否则修饰键会卡在远端 |
| 焦点捕获 | ✅（画面有焦点时应用快捷键不触发） | ✅ | 输入走真实 `<input>`，全局快捷键处理器会跳过表单元素 |
| 中文输入法 | ✅（隐藏输入框接 IME 组合） | ✅ | 组合结束后按 Unicode 事件发回 |
| 远端指针形状 | ✅ | ✅ | 服务端形状按「画布 CSS 光标」与「Windows 原生 `HCURSOR`」两条路下发；远端隐藏时两条路都不显示 |
| 剪贴板（文本） | ✅ | ✅ | CLIPRDR 通道；服务端不支持时降级重连 |
| 剪贴板（图片/文件） | ✅ | ✅ | 系统剪贴板后端原生支持 CF_DIB 图片与文件列表；Windows 与 macOS 都要自建桥（Windows 的 `WinClipboard` 必须在带消息循环的主线程创建，§6.2） |
| 链路延迟 RTT | ✅（服务端自报） | ✅ | 服务端不上报时不显示 |
| 远端 DPI 缩放 | ✅（100% / 匹配显示器） | ✅ | 匹配显示器按本机缩放请求 |
| 远端分辨率跟随 | ✅（显示控制通道） | ✅ | 服务端不支持该通道时静默忽略 |
| 图形通道（H.264） | ✅（系统解码器） | ✅（bundled OpenH264） | 见 §13.3 |
| 全屏铺多显示器 | ✅ | ✅ | 本机显示器布局经 RDPEDISP 发给远端 |

### 13.3 半透明窗口：图形通道的差异（已解决）

Windows 11 的 Mica/亚克力窗口在**传统位图通道**下由服务端带 alpha 下发，客户端
在帧缓冲上合成——于是窗口看起来是半透明的（实测内容区采样为壁纸与白色的混合值）。
motty 不出现这个现象，是因为它开了 **RDPGFX 图形通道**：服务端先把窗口合成好、
再编码成 H.264 发过来，画面天然不透明。

**已解决**：开启 `ironrdp-client` 的 `openh264` 特性后，客户端有了 H.264 解码器
（bundled OpenH264，C++ 源码随 crate 编译，三平台通用），图形通道随之默认开启——
服务端先合成好窗口再编码下发，**半透明消失**（实测窗口内容区采样从混合值变成纯白），
画质与带宽同时变好。

各平台的解码器来源：`ironrdp-client` 的 `H264DecoderFactory::platform_default()`
——开了 `openh264` 用 bundled OpenH264；Windows 不开 `openh264` 时用系统
Media Foundation（`ironrdp-egfx-native`）；macOS/Linux 不开则没有解码器
（图形通道自动关闭）。

### 13.4 仍未对齐的 motty 能力

| motty 能力 | 差距 | 取舍 |
|---|---|---|
| 音频播放（rdpsnd） | 未实现 | RDPSND 依赖 Opus 编解码：要么构建期装 cmake 编译 bundled Opus，要么系统装 libopus；性价比低，暂不做 |
| 剪贴板文件传输 | 已实现（无独立 UI） | 走**系统剪贴板**：远端复制文件 → 本机剪贴板发布稀疏占位，访达粘贴时才去远端取字节（§6.2）。motty 有完整的文件列表/分段下载 UI；我们复用操作系统剪贴板，行为与 Windows RDP 一致，代价是保存位置由用户在访达里选 |
| RDP 经跳板机连接 | 未实现 | `ironrdp-client` 自己拨号、只接受 TCP 目的地；要用跳板链得改用底层 `ironrdp-session` + `ironrdp-connector` 自行组装 |
| 隐藏标签时暂停远端更新 | 未实现 | motty 用 Suppress Output 让服务端停发，切回时再要一次整屏重绘；我们后台照常收帧、切回时整幅重画即可，代价是后台流量 |
| 标签页移到新窗口 | 未实现 | motty 可把标签拖出成独立窗口；Rhost 的会话归属、帧通道与原生视图都绑在主窗口上，跨窗口要重做这几层，收益有限。铺满时的标签页管理已由工具条的「标签页」入口补上（§7.5） |
| TLS 兼容模式 / 标准 RDP 安全 / CredSSP 兼容模式 | 未实现 | 属于安全层开关，需要时再加 |
| 证书固定（pin store） | 未实现 | 首版沿用 ironrdp 默认（不校验证书），界面已标注 |

### 13.5 与 motty 的代码对照

motty 是 Apache-2.0 的开源实现（`github.com/t8y2/motty`），其 RDP 部分分两层：

- `internal/rdpcore/`：约 1.3 万行的 Go 自研 RDP 协议栈（含 `egfx` 图形通道、
  `fastpath` 输入、`cliprdr`、`disp` 显示控制）；
- `internal/desktop/`：协议无关的会话/画面框架，其中 `frame.go` 的
  `Frame`/`Present` 就是「变化矩形 + 只贴变化部分」的呈现模型。

Rhost 的分层与之对应：协议栈用 `ironrdp-client`（Rust 生态里同定位的实现），
画面框架按 motty 的 `Frame`/`Present` 模型实现（见 §7.1）。差异集中在两点：

1. **协议栈不是同一份代码**：`ironrdp-client` 与 motty 的 `rdpcore` 是两套独立
   实现，行为大体一致（都做登录后整屏重绘、图形通道合成、fast-path 输入），
   但细节（认证协商、剪贴板文件、锁键同步）各有取舍；
2. **motty 的 rdpcore 是 Go**，整体移植到 Rust 不划算；按需对齐逻辑（呈现模型、
   按字符发键、刷新请求）比搬运代码更合适。

`ironrdp-client` 已经会在登录完成后主动请求一次整屏重绘
（`ActiveStage::request_full_redraw`，走 Refresh Rect PDU，与 motty 的
`Client.RefreshRect` 同一机制），因此初始画面不必额外补一次刷新。

### 13.6 会话生命周期：桌面会话的坑

同一台 Windows 主机只允许一个 RDP 会话，连接时必须避免自伤：

- 关闭标签页要真正断开后端（`desktop_disconnect`）。之前误用 SSH 的
  `disconnect_session`，远端会话留着不散，下次连接反而把服务端会话顶掉，
  表现为「另一个用户已连接」的断开原因；
- 同一会话不允许并发两条连接：面板挂载与列表监听都可能触发建连，
  两条并发会让服务端把先建的那条踢掉；
- 断线的会话再点主机应当重连，而不是只聚焦一个死会话。

## 14. 拖放上传：把本地文件拖进画面

### 14.1 协议边界：RDP 本身传不了拖放

RDP 的鼠标事件（fast-path `MouseEvent`）只带坐标与按键沿，**不携带 OLE 拖放
数据**。所以「把本地文件拖进远端窗口」在协议层面做不到——Windows 自带的
mstsc 也一样不支持，它只能让你在远端用 Ctrl+V 粘贴。

能做的最接近的事：**画面弹窗是本机窗口**（Windows 上是独立的 `WS_POPUP`
顶层窗口 `RhostDesktopView`），拖放这一侧可以由我们自己接。

### 14.2 实现：拖入 → 本机剪贴板 → 远端粘贴即得

```
本机资源管理器拖文件
   ↓（OLE 拖放，落在本机画面弹窗上）
WM_DROPFILES
   ↓ DragQueryFileW 取路径
写进本机剪贴板（CF_HDROP）
   ↓ 剪贴板内容变了
主线程上的 WinClipboard 监听窗口收到 WM_CLIPBOARDUPDATE（Windows 剪贴板桥，§6.2）
   ↓ 发现剪贴板里有文件（CF_HDROP）；announce_while_active(true) 保证窗口在前台也通告
SendInitiateFileCopy：把文件列表通告给远端（CLIPRDR）
   ↓
远端按 Ctrl+V → 远端发起 FileContentsRequest 向本机逐段取内容
   ↓
文件落到远端
```

关键点：

- **CLIPRDR 的文件内容流是双向的**。协议栈的 `ClipboardMessage` 里有
  `SendInitiateFileCopy`（本机文件列表通告给远端）与
  `on_file_contents_request`（远端来要文件内容），Windows 后端
  （`ironrdp-cliprdr-native/src/windows/clipboard_impl.rs`）都实现了。
  所以「本机文件 → 远端」不需要额外的协议支持。
- **前提是主机开了「共享剪贴板」**：CLIPRDR 通道是握手时决定的
  （`with_clipboard`），没开就没有这条通路。
- **RDP 不传拖放目标**：我们不知道文件被拖到了远端哪个程序上，远端只能
  粘到当前焦点窗口。要做到「拖到某个具体窗口并自动粘贴」，得在远端配一个
  助手程序。

### 14.3 各平台的实现要点

| 平台 | 状态 | 要点 |
|---|---|---|
| Windows | **已实现** | 原生视图 `DragAcceptFiles(hwnd, true)` 接受拖放；`window_proc` 处理 `WM_DROPFILES`（`DragQueryFileW` 取路径、`DragFinish` 收尾）；把路径按 `DROPFILES` 头 + UTF-16 路径列表的格式写进剪贴板（`OpenClipboard`/`EmptyClipboard`/`SetClipboardData(CF_HDROP)`，内存用 `GlobalAlloc(GMEM_MOVEABLE)`） |
| macOS | **未实现** | 原生视图是 `NSView`（`desktop/view/macos.rs`），要走 AppKit 的拖放：在视图上实现 `NSDraggingDestination`（`registerForDraggedTypes:` + `draggingEntered:`/`performDragOperation:`），从 `NSDraggingInfo` 的 pasteboard 取 `public.file-url` 列表；拿到路径后同样要写进**本机**剪贴板（`NSPasteboard` 的 `fileURL` 类型），交给 `ironrdp-cliprdr-native` 的 `MacClipboard` 通告给远端。注意 macOS 的剪贴板桥在主线程（`ClipboardBridge`），写剪贴板与通知都要切到主线程 |
| Linux | **未实现** | 原生视图是 GTK 绘制区（`desktop/view/linux.rs`），要用 `gtk::DragSource`（读 `gdk::FileList`，`gdk::ContentProvider` 的 `gdk::FileList::from_uris`）+ `gtk::DropTarget`，拿到 `gdk::File` 的 URI 后转成本机路径，写进剪贴板（GTK 4 的 `gdk::Clipboard::set_files`）再由 Linux CLIPRDR 后端通告 |

三端的共同后半段是现成的：**只要本机剪贴板里出现了文件，协议栈就会通告给
远端**。平台差异只在「怎么把拖进来的文件变成剪贴板里的文件」。

### 14.4 提示

拖入后前端弹一条 toast：「已把 N 个文件放进剪贴板（在远端按 Ctrl+V 即可粘贴）」。
通知走剪贴板事件通道（`ClipboardNotice::LocalFilesDropped`，`direction: "local"`），
与「远端复制文件到本机」的方向相反，前端按 direction 给不同文案。

## 15. 分期与未覆盖

| 期 | 内容 | 状态 |
|---|---|---|
| 一 | 会话模型、帧协议、直连与经 SSH 传输、VNC 后端、画布渲染与键鼠 | **已落地** |
| 二 | RDP 后端（ironrdp-client，传统位图） | **已落地** |
| 三 | 证书固定、H.264 图形通道、平台解码器 | 后续 |
| 四 | 剪贴板双向、远程分辨率调整、质量档位、导入导出 | 后续 |

未覆盖（首版不做）：音频、多显示器、文件传输、网关/Entra、RA2。
