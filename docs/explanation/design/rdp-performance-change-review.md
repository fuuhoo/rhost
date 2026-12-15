# RDP 画面流畅性优化方案评审稿（第三、四轮）

> description: 供专家评审的 RDP 画面流畅性第三、四轮改动说明：背景、方案、风险点与验证缺口

> created: 2026-12-15 14:30:00

> updated: 2026-12-15 14:30:00

> author: WorkBuddy

## 0. 评审须知

- **评审对象**：仓库 `/Users/cw/code/rhost` 当前工作区相对 `HEAD`（`638a4ed`）的**未提交改动**。基线可以用 `git diff 638a4ed` 查看。
- **评审目标**：判断方案是否正确、参数是否合理、有没有遗漏的风险或更好的做法；**本次只评审，不修改任何文件**。
- **代码入口**：`src-tauri/src/desktop/rdp.rs`、`src-tauri/src/desktop/mod.rs`、`src-tauri/src/desktop/view/windows.rs`、`src-tauri/src/desktop/view/scale.rs`（新增）、`src-tauri/src/desktop/view/macos.rs`、`src-tauri/Cargo.toml`。
- **设计背景**：`docs/explanation/design/remote-desktop-performance-design.md`（§1–§15 为前两轮，§16、§17 为本轮文字说明）。
- **输出要求**见文末 §6。请把「结论、阻塞问题、非阻塞建议、对 Q1–Q11 的判断、需要补充的验证」写清楚，每条尽量给到 `文件:行`。

## 1. 背景：要解决什么问题

用户反馈（Windows 真机使用 RDP）：

1. **刚登录时画面像一排排大格子刷过去**，不是整片出来；
2. 画面**有卡顿感**，拖动/滚动不跟手；
3. 整体流畅性与 [motty](https://github.com/t8y2/motty) 仍有差距。

前两轮（已提交）已经完成了：统一 BGRA 像素序、原生渲染视图、脏矩形上屏、几何契约、Windows 独立顶层弹窗、HALFTONE 缩放方案等，详见设计文档 §1–§15。

第四轮开头把 motty 的 RDP 链路与 rhost 逐段对比（§17.1），结论是差距主要不在协议栈，而在两处：

- **每帧要过多少遍整屏内存**：H.264 解码后 YUV→RGBA 逐像素转码、帧在 `DesktopFrame → 载荷 → FrameBuffer` 间多次整屏拷贝；
- **是否用硬件解码 / GPU 纹理增量上屏**：motty 用系统硬件解码器 + viva 瓦片 GPU 纹理；rhost 用软件解码 + 整帧上传/CPU 缩放。

本轮（第三、四轮）只做了**收益确定、不引入新依赖、可在当前代码结构内落地**的部分，目标：

| 目标 | 做法 |
|---|---|
| 消除登录首屏「格子刷过去」 | 首屏按脏区覆盖率合并出帧，整屏拼完整再呈现 |
| 降低 Windows 每帧上屏耗时 | 用 Rust 多线程双线性缩放替换 GDI HALFTONE（28ms → 1~2ms 量级），贴图移到画面状态锁之外 |
| 降低解码后转码开销 | YUV→RGBA 改色度查表 + 32 位打包写入；尝试减少中间 YUV 平面分配 |
| 消除 dev 构建假慢 | `profile.dev` 开优化 |
| 减少每帧重复分配/构造 | 缩放采样表 `Sampler` 跨帧复用；macOS `CGColorSpace` 复用 |

**明确不在本轮范围**（留给后续，见设计文档 §17.3）：硬件解码（VideoToolbox / Media Foundation + D3D）、macOS 瓦片 GPU 上屏、Windows GPU 缩放合成、减少两端之间的整帧拷贝、色度双线性上采样。

## 2. 约束与前提

- 技术栈：Tauri 2 + Rust + Vue 3；后端测试用 `cargo test --offline`（**不新增任何 crate 依赖**）。
- 画面链路既有硬约束（前两轮确定，本轮未改）：
  - 画面缓冲与 IPC 载荷统一 **BGRA**，原生路径不做通道转换；
  - 高频帧走 Tauri `Channel<InvokeResponseBody>` 的 `Raw`；
  - 原生视图是 webview 的兄弟视图且盖在其上；
  - Windows 上 WebView2 是独立 DirectComposition 合成链，原生画面用**独立顶层弹窗**（owner = 主窗口）显示。
- 验证条件限制（重要）：
  - 开发机是 **macOS**，只在 macOS 上编译并跑了单测；
  - Windows 目标交叉编译检查被外部依赖 `aws-lc-sys` 缺 `windows.h` 挡住，**Windows 代码本轮没有编译验证过，也没有真机复测**；
  - 没有在真实 RDP 会话里采集首屏耗时、帧间隔分布、缩放耗时。

## 3. 改动清单

相对 `638a4ed`：7 个文件修改 + 1 个新文件（另含文档 §16/§17 的 86 行补充）。核心改动 700 余行，其中约一半是注释与单测。

| 编号 | 文件 | 改动 | 目的 |
|---|---|---|---|
| A1 | `rdp.rs` `Batch`（1568–1646）、`event_loop`（1650 起） | 出帧合并从固定 16ms 改为按「首屏 / 普通」两档 + 脏区覆盖率判定 | 首屏整片呈现；普通交互保持低延迟 |
| A2 | `rdp.rs` `DesktopSize` / 尺寸变化 / `Connected` 分支 | resize/换分辨率时清掉整屏黑脏区并重新进入首屏状态 | 避免先发黑帧闪一下、避免黑脏区把覆盖率瞬间顶到 100% |
| B1 | `windows.rs` `present()`（939） | 贴图移到画面状态锁之外，锁内只拷贝脏块进源 DIB | 防止一次整幅贴图堵住帧转发任务 |
| B2 | `windows.rs` `blit()`（1044）、`Scaled`（155）、`paint()`（1389）、`view/scale.rs`（新） | 需明显缩放时改用 Rust 多线程双线性缩到缓存 DIB，再 1:1 SRCCOPY；`WM_PAINT` 命中缓存也 1:1 贴；采样表跨帧复用 | 替换 28ms 的 GDI HALFTONE，降低 UI 线程占用与块状抖动 |
| C1 | `rdp.rs` `Avc420Only::decode`（1432 起）、`chroma_tables`（1509） | YUV→RGBA 热循环改 256 项色度查表 + 按像素对计算 + u32 打包写入 | 减少整屏逐像素转码开销 |
| C2 | `rdp.rs` `Avc420Only::decode_yuv420_into`（1483） | 包装器覆写该 trait 方法，转发给内层解码器 | 减少一份中间 YUV 平面分配（**是否生效见 Q3**） |
| D1 | `view/scale.rs` `Sampler`（126） | 源/目标尺寸不变时复用采样表，不再每帧 `axis_table` 浮点计算与分配 | 去掉每帧两次表构造 |
| E1 | `macos.rs`（47–103、199–218） | `CGColorSpace::create_device_rgb()` 建视图时创建一次，跨帧复用 | 去掉每帧新建色彩空间 |
| F1 | `Cargo.toml`（154–160） | `[profile.dev] opt-level=2, debug=1`，依赖 `opt-level=3` | dev 构建不再按 O0 跑逐像素循环 |
| G | `docs/explanation/design/remote-desktop-performance-design.md` | 补 §16、§17 | 记录本轮结论与后续大项 |

### 3.1 A：出帧节奏 `Batch`

**旧实现（`HEAD`）**：收到第一块画面变化时把 `flush_at` 设为 `now + 16ms`，到点出帧。不区分首屏与交互，也不管画面是否已经拼完。

**新实现**（`rdp.rs:1568–1646`）：

```
complete = coverage >= 0.85
large    = initial_pending
if large && !complete:  quiet = 12ms, max_hold = 100ms
else:                   quiet = 3ms,  max_hold = 16ms
flush_at = min(now + quiet, first + max_hold)
```

- `coverage` 来自 `DesktopFrame::dirty_coverage()`（`mod.rs:279`）：当前待发送脏区面积之和 / 整屏面积（上限 1.0）。`mark_dirty`（`mod.rs:204`）会合并/吸收相交或相邻矩形，已覆盖和能覆盖别人的会被替换，因此脏矩形之间**两两不相交**，面积求和等于并集面积。
- `Batch::finish()` 在每次出帧后调用：若本帧 `coverage >= 0.85`，置 `initial_pending = false`（退出首屏照料）；随后清空 `first/last/coverage/flush_at`。
- 进入首屏状态：`Batch::new` 默认 `initial_pending = true`；`Connected` 事件、`DesktopSize` 事件、以及收到更新时发现画面缓冲尺寸变了（`f.size() != (w,h)`）都会调用 `restart_initial(now)`；此时先 `resize`、再 `take_dirty()` 清掉 resize 产生的整屏黑脏区。
- 兜底窗口：`initial_pending` 为真且距 `initial_at` 超过 5s，`note()` 里自动退出首屏档。
- 通道满（`TrySendError::Full`）：旧 `pending` 保留，调用 `batch.note(now, 0.0)` 重新排唤醒点，下一拍再送。

单测（`rdp.rs` tests）：`首屏碎块等拼完整再出帧`、`大范围重绘也有最大等待上限`、`首屏完成后大范围更新也走短节奏`、`首屏拼完整后小变化恢复短静默`、`普通交互最多等十六毫秒`；`mod.rs`：`脏区覆盖率按面积累计`。

### 3.2 B：Windows 上屏与缩放

**旧实现**：`present()` 全程持有画面状态锁（`shared.state`），在里面把脏块拷进 DIB，然后调用 `blit()`；`blit()` 每帧整幅 `StretchDIBits`；缩放比偏离 1:1 超过 ±2% 时用 `HALFTONE`（设计文档 §13.2 实测整幅约 28ms，卡住 UI 线程）。

**新实现**（`windows.rs`）：

- `present()`：在 `state` + `dib` 两把锁内完成「必要时重建 DIB、拷脏块、取走 `dirty`」，释放两把锁后再调用 `blit()`；日志与上屏耗时统计不变。
- `blit()`：
  1. 取客户区宽高；`stretch_mode()` 判近 1:1（±2%）→ 仍走 `COLORONCOLOR` 整幅贴（约 0.02ms）；
  2. 否则锁定 `scaled` 缓存（客户区大小的 DIB）：尺寸变了就新建；采样表不匹配就重建 `Sampler::new(sw, sh, dw, dh)`；把源 DIB 与缓存 DIB 用裸指针转 `&[u8]` / `&mut [u8]`，调用 `sampler.apply(src, dst)` 做整幅双线性缩放，然后 `COLORONCOLOR` + 1:1 `StretchDIBits` 贴缓存；
  3. 缓存 DIB 创建失败时退回 `HALFTONE` 整幅贴（保证画面正确，但会慢）。
- `paint()`（`WM_PAINT`）：若 `scaled` 缓存的尺寸与源 DIB、客户区都对得上，直接 1:1 贴缓存；否则按老的 `stretch_mode` + `StretchDIBits` 重画。
- 锁顺序：`installed`/`state → dib → scaled`；`present()` 释放 `state`、`dib` 后才进 `blit()` 再取 `dib → scaled`；`paint()` 为 `dib → scaled`。两者均在 UI 线程执行。
- 缩放实现（`view/scale.rs`）：
  - 像素中心对齐：`f = (i + 0.5) * src/dst - 0.5`，夹到 `[0, src-1]`；`i0 = floor(f)`、`i1 = min(i0+1, src-1)`，权重取 8 位定点 `w = round((f - i0) * 256)`（0..=256）；
  - `blend` 对 B/G/R 三通道做 4 点加权：`(Σ c·w + 32768) >> 16`，alpha 一律写 `0xff`；按 u32 读写 BGRA；
  - 大图（`dw*dh >= 64000`）按行拆给最多 4 个线程（`std::thread::scope`，`rows_per = ceil(dh/threads)`），小图单线程；
  - 单测：尺寸不变逐像素一致、纯色缩放不变色且 alpha 顶满、放大有平滑插值。

### 3.3 C：H.264 解码后的 YUV→RGBA

- `Avc420Only::decode` 仍先调用 `self.inner.decode_yuv420_into(data, &mut self.scratch)` 复用 scratch 平面；随后逐行、按像素对（每 2 个相邻像素共用一组 U/V）：
  - 色度项查表：`du[u]=475*(u-128)`、`dg_u[u]=-48*(u-128)`、`dv[v]=403*(v-128)`、`dg_v[v]=-120*(v-128)`（BT.709 全范围，与 `yuv_to_rgba` 参考公式一致）；
  - 每像素：`luma=256*y`，`r=clamp((luma+dv)>>8)`，`g=clamp((luma+dg_u+dg_v)>>8)`，`b=clamp((luma+du)>>8)`，打包 `0xff00_0000 | b<<16 | g<<8 | r`，`to_le_bytes()` 写入行缓冲；
  - 奇数宽度时最后一对只写存在的像素（`pair_end = min(x+1, w)`）。
- 新增单测 `按像素对转换与参考公式一致`（3×2 奇宽画面与逐像素参考逐字节比对）；原 `yuv_to_rgba` 保留为 `#[cfg(test)]` 参考实现。
- 新增包装器覆写 `decode_yuv420_into`（转发内层），意图是协议栈调用该接口时复用外部 `out` 平面，见 **Q3**。

### 3.4 D/E/F：其它

- **D1**：`Sampler` 缓存 `xs`/`ys` 采样表，`matches()` 判断尺寸是否一致；`apply()` 按行多线程缩放。`Windows` 的 `Scaled` 持有 `Option<Sampler>`，`present` 路径的 `blit()` 在尺寸变化时重建。
- **E1**：macOS `ViewState` 增加 `color_space`，`perform` 里 `clone()` 后再用于 `CGImage::new`（`CGColorSpace` 的 clone 是引用计数，不新建对象）。
- **F1**：`[profile.dev]` 为 dev 构建开优化（本包 2 级、依赖 3 级、`debug=1`），代价是首次/依赖变动后重编译变慢。

## 4. 验证现状

- `cargo test --offline --lib`：**457 passed，0 failed，1 ignored**。
- 新增/更新的单测覆盖：
  - `Batch` 节奏：首屏碎块等待、拼满 ≥85% 立即出帧、100ms 最大等待、首屏完成后大范围更新回到短节奏、首屏完成后小变化短静默、普通交互 16ms 上限；
  - `dirty_coverage` 按面积累计；
  - YUV 转码按像素对与参考公式一致（含奇数宽度）；
  - `scale.rs` 恒等、纯色、放大插值三个用例。
- **未验证（请评审时按缺口看待）**：
  1. Windows 目标本轮**没有编译通过**（`aws-lc-sys` 交叉检查缺 `windows.h`），`windows.rs` 的 unsafe 代码、win32 API 调用、类型签名没有任何编译保障；
  2. 未在 Windows 真机复测「刚登录首屏」与「缩放模式」实际效果；设计文档里的「Rust 缩放 1~2ms」「去掉 HALFTONE 的 28ms」中，28ms 来自 §13.2 实测，Rust 缩放耗时是估算/旧记录，**本轮没有在目标机复测**；
  3. 未采集真实 RDP 会话的首屏分块到达时序、帧间隔分布、通道满重试次数；
  4. macOS 只做了 `CGColorSpace` 复用，未做上屏前后对比测量；
  5. dev profile 优化对增量编译时间、二进制大小的影响未测。

## 5. 待评审问题（请逐条给判断）

**Q1｜首屏判据「脏区覆盖率 ≥85%」是否有误判风险？**
首屏档只在 `initial_pending && !complete` 时生效。如果登录界面本身只变化一小块（例如居中登录框、<85% 屏），覆盖率永远到不了 85%，会一直按 12ms 静默/100ms 上限走，直到 5s 兜底退出，期间小变化也被额外延迟；反过来，若首批到达的局部块覆盖率恰好≥85%，会立即走 3ms 档，后续零碎块可能又以 16ms 节奏补上。是否应改用「连续无新块静默时长」或「覆盖率 + 静默」组合判据？请给出你认为更稳的判定方式与参数。

**Q2｜参数（85% / 12ms / 100ms / 5s）是否合理？**
首屏最多多等 100ms 是否会带来可感知的登录延迟？慢网络下首屏超过 5s 会退出首屏档、回到 16ms 节奏重新出现逐排刷屏，这个取舍是否可接受？是否需要按 RDP 更新区域的实际粒度（AVC 64×64 块 / 位图 128 行横条）自适应？

**Q3｜`Avc420Only::decode_yuv420_into` 覆写是否为死代码？**
`Avc420Only::supports_yuv420()` 返回 `false`，协议栈（ironrdp-egfx）对这类解码器 AVC420 路径调用 `submit()`，默认实现走 `decode()`；AVC444 在能力过滤处就被挡掉。也就是说新增的 `decode_yuv420_into` 覆写按现有调用链**不会被协议栈调用**。请判断：删除它、保留作防御，还是改为真正有收益的形态（例如把 `decode()` 里的 YUV→RGBA 也挪到可复用缓冲）？

**Q4｜通道满时的 `batch.note(now, 0.0)` 语义是否正确？**
`try_send` 满时保留旧 `pending`，调用 `batch.note(now, 0.0)` 重新排唤醒点。此时 `finish()` 已清空本批 coverage，旧 `pending` 是若干拍之前的快照；新的变化继续并进 `frame` 缓冲，等待下一次 `encode_update`。请检查是否存在：旧帧重复发送、低覆盖时被重新按 12ms 档等待、`pending` 期间 `dirty` 被 `encode_update` 意外清空等边界问题。

**Q5｜Windows 每帧整幅 CPU 缩放的代价与局部缩放可行性**
当前即使只变化一小块，也要整幅双线性缩放一次（`dw*dh≥64000` 时每帧用 `thread::scope` 临时起最多 4 个线程）。在目标机上每帧 1~2ms 是否站得住？是否值得只缩放脏块对应的目标行/矩形以省 CPU？注意之前 §13.2 发现「分块 StretchDIBits + HALFTONE」会有块间色差，双线性用统一采样表按目标区缩放是否不存在该问题？以及是否值得改成常驻线程池？

**Q6｜Windows 锁、缓存命中与回退路径**
- `blit()` 持 `dib`、`scaled` 两把锁做缩放（1~2ms），期间转发线程仍能更新 `state`（`present()` 已先释放 `state`），但下一个 `present()` 会被 `dib` 锁挡住；这个临界区长度是否可以接受？有无更细粒度的做法？
- `Scaled.sampler` 为 `None` 时 `blit()` 返回 `ready=false` 回退 HALFTONE；但 `paint()` 的缓存命中条件只看 `src_w/src_h` 与尺寸，没有校验 `sampler.is_some()`，是否需要收紧？
- 缓存 DIB 创建失败回退 `HALFTONE` 是否可接受（慢但正确），还是应报错/降级到别的路径？
- `Dib::create(hdc, cw as u16, ch as u16)` 的 `u16` 截断与负高度/stride 假设（32bpp DIB 每行恰好 `w*4`）是否安全？

**Q7｜YUV 转码细节**
- 色度表每帧构造一次（4×256 项），是否改为 `const`/`OnceLock`？
- `packed.to_le_bytes()` 依赖小端；项目三平台是否都为小端（是否需要注明或改 `to_ne_bytes` 语义一致）？
- `decode()` 中每帧仍 `vec![0u8; w*h*4]` 整屏分配，是否本轮就该改为复用缓冲（`DecodedFrame` API 所有权限制如何绕开）？
- `yuv_to_rgba` 加 `#[cfg(test)]` 后非测试构建没有参考校验；是否保留为非 test 的 `#[inline]` 供其它路径使用？

**Q8｜`[profile.dev]` 开优化的副作用**
全局 `opt-level=2/3`、`debug=1` 会让 `tauri dev` 首次/改依赖后重编译明显变慢，也改变调试体验（变量被优化、断点行为）。是否更稳妥地只对性能模块提高优化、或降到 `opt-level=1` / `debug=2`？请评估这一取舍是否值得作为仓库默认值。

**Q9｜首屏时序假设是否成立**
请结合 ironrdp-egfx 的 `DesktopUpdate` 产出方式判断：登录首屏是否确实会以大量小矩形分多批到达、使 `dirty_coverage()` 从低到高增长？是否存在「服务端整屏一条 update 直接到」的情况（此时 `coverage=1`，`complete` 立即成立，首帧走 3ms/16ms 档）？以及 `DesktopSize`/`Connected` 的先后顺序与 `restart_initial` 的调用位置是否覆盖了所有首次整屏重刷场景？

**Q10｜范围与优先级是否认可**
本轮 macOS 只做了 `CGColorSpace` 复用，没有动「每帧整屏 `clone` + 重建 `CGImage` 替换 `layer.contents`」这个更大开销；Windows 仍用 CPU 双线性 + GDI 贴图而非 GPU 合成。设计文档 §17.3 把后续大项排为：硬件解码 → macOS 瓦片上屏 → Windows GPU 缩放/合成 → 减少帧拷贝 → 色度上采样。这个排序是否合理？是否应该先做某一项再继续调本轮参数？

**Q11｜测试是否充分、缺哪些场景**
现有单测全部是逻辑层/模拟时间，覆盖了节奏判定与缩放算法。请指出缺失的关键用例，例如：通道满重试、`DesktopSize` 清脏区、`paint()` 缓存命中、`Sampler` 多线程与单线程结果一致性、极端窄高尺寸、2×2 → 1×1、奇数源/目标宽高、并发锁序压力测试等；以及是否值得为 Windows 侧加可编译的单元测试（抽象掉 win32 调用）或在 CI 增加 Windows 构建/测试。

## 6. 评审输出要求

请只输出评审意见（**不要修改文件**），包含：

1. **结论**：通过 / 有条件通过 / 驳回（一句话理由）；
2. **阻塞问题**：按 `文件:行` 列出，说明问题、为何必须改、建议改法；
3. **非阻塞建议**：可后续处理但值得记录的点；
4. **对 Q1–Q11 的逐条判断**（可合并相关项）；
5. **需要补充的验证**：按优先级列出 Windows 真机复验项与可直接执行的观测/命令（如需要加日志/指标请说明看什么数值、阈值多少算正常）。

## 7. 复现命令

```bash
cd /Users/cw/code/rhost
git diff 638a4ed --stat
git diff 638a4ed -- src-tauri/src/desktop/rdp.rs
cd src-tauri && cargo test --offline --lib          # 457 passed, 1 ignored（macOS）
```

## 8. 评审后处理

评审结论为**有条件通过**：5 个阻塞项（统计 tick 截断等待窗口、通道满 pending 滞留、
`decode_yuv420_into` 死代码与文档不符、DIB 尺寸 u16 截断越界写、首屏退出判据与
ironrdp 首帧整屏更新不符）与若干非阻塞项已按评审意见修复，实现与单测见
`remote-desktop-performance-design.md` §18。仍未完成的是 Windows 真机复验与
CI 首次运行验证。

## 相关文档

- [远程桌面画面流畅性优化：过程与结论](./remote-desktop-performance-design.md)（§16、§17 为本轮说明）
- [远程桌面（VNC / RDP）总体设计](./remote-desktop-design.md)
