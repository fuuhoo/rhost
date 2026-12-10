# 远程桌面（VNC / RDP）设计方案

> description: 目标主机以图形桌面方式连接的会话模型、传输复用（直连 / SSH 跳板链）、VNC 与 RDP 后端选型、前端画布渲染与输入回传
>
> created: 2026-12-09 17:40:00
>
> updated: 2026-12-09 17:40:00
>
> author: [fubin](https://github.com/fubin)

---

章节目录：1. 设计目标与硬约束 · 2. 对标产品与差距 · 3. 会话模型 · 4. 传输层 · 5. VNC 后端 · 6. RDP 后端 · 7. 前端渲染与输入 · 8. 主机模型与凭据 · 9. IPC 协议 · 10. 安全考量 · 11. 测试与验证 · 12. 分期与未覆盖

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

明确不做的（motty 有、Rhost 不做）：多显示器布局、RDP 音频与麦克风、剪贴板文件传输、RDP RTT 显示、H.264 图形通道（首版）、RA2/RA256 加密、Apple Remote Desktop 认证、RDP 网关与 Entra 登录。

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
  - 物理键不认识时才退回 Unicode 事件（输入法提交的字符走这条）。
- **限制**：客户端引擎自己拨号（目的地只能是 TCP），因此 **RDP 暂不支持经跳板机
  连接**；要走 SSH 通道需改用底层 `ironrdp-session` + `ironrdp-connector` 自行
  组装（连接器支持手工传入字节流），工作量另计。

## 7. 前端渲染与输入

新增 `DesktopPane.vue`：每个桌面会话一个 `<canvas>`。

- 渲染：后端帧到达 → `putImageData` 绘制变化矩形（脏矩形直接贴，不整帧重传）；
- 缩放：默认「适应窗口」，另有「1:1」；按 `devicePixelRatio` 处理，避免高分屏发虚；
- 输入：画布获得焦点后捕获 `keydown`/`keyup`/`mousemove`/`mousedown`/`mouseup`/`wheel`，转成桌面事件回传后端；
- 焦点：画布聚焦时终端快捷键失效（与 motty 的焦点捕获同义），用 `Ctrl+Alt+G` 释放键盘；
- 工具条：缩放模式、全屏、剪贴板开关、断开（放在画布上方浮层，不遮挡远端任务栏）。

工作台按活动会话的 `connType` 分派渲染器（SSH → `TerminalPane`，VNC/RDP → `DesktopPane`），两者共用同一个会话标签栏。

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
| `desktop_set_clipboard` | `backendId`、文本 | — | 本地 → 远端剪贴板 |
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
主动发 `FramebufferUpdateRequest`——连上先要一帧，收到一帧就续要下一帧，
空闲时再定期兜底（200ms）。少了这一步，握手成功但画面永远空白。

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

### 13.1 与 motty 对齐的补充能力

| motty 能力 | 我们的实现 | 备注 |
|---|---|---|
| 剪贴板双向（文本） | ✅ CLIPRDR 通道，按主机开关 | 服务端不支持该通道时**自动降级**（关掉剪贴板重连一次），不把会话判死 |
| 显示网络延迟（RTT） | ✅ 服务端自报的 MS-RDPBCGR 网络特征 | 服务端不上报时不显示（motty 同样显示「RTT —」） |
| 远端鼠标指针形状 | ✅ `PointerBitmap` 事件 → CSS 光标 | 远端隐藏指针时本机也不显示 |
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
| 远端指针形状 | ✅ | ✅ | 服务端形状转 CSS 光标；远端隐藏时本机也不显示 |
| 剪贴板（文本） | ✅ | ✅ | CLIPRDR 通道；服务端不支持时降级重连 |
| 剪贴板（图片/文件） | ✅ | ✅ | 系统剪贴板后端原生支持 CF_DIB 图片与文件列表，开了剪贴板通道即有 |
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
| H.264 图形通道 | 未实现 | motty 走操作系统解码器；我们要么编 bundled openh264（C++ 依赖），要么自己写 VideoToolbox/MediaFoundation 解码器 |
| 多显示器布局 | ✅ | 已做：本机显示器经 `display-info` 枚举，全屏时把逻辑布局经 RDPEDISP 发给远端 |
| RDP 经跳板机连接 | 未实现 | `ironrdp-client` 自己拨号、只接受 TCP 目的地；要用跳板链得改用底层 `ironrdp-session` + `ironrdp-connector` 自行组装 |
| TLS 兼容模式 / 标准 RDP 安全 / CredSSP 兼容模式 | 未实现 | 属于安全层开关，需要时再加 |

## 14. 分期与未覆盖

| 期 | 内容 | 状态 |
|---|---|---|
| 一 | 会话模型、帧协议、直连与经 SSH 传输、VNC 后端、画布渲染与键鼠 | **已落地** |
| 二 | RDP 后端（ironrdp-client，传统位图） | **已落地** |
| 三 | 证书固定、H.264 图形通道、平台解码器 | 后续 |
| 四 | 剪贴板双向、远程分辨率调整、质量档位、导入导出 | 后续 |

未覆盖（首版不做）：音频、多显示器、文件传输、网关/Entra、RA2、Apple Remote Desktop。
