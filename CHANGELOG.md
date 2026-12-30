# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/).

[中文](./CHANGELOG.zh-CN.md) · **English**

## [Unreleased]

## [2.24.3] - 2026-12-30

### Fixed

- **Fixed mirror switching failing with 404 (`.../linux/ubuntu`) on hosts with Docker's apt repo**: Docker's official apt source is `https://download.docker.com/linux/ubuntu`. The previous logic replaced its hostname with the target mirror while keeping `/linux/ubuntu`, producing URLs like `https://mirrors.aliyun.com/linux/ubuntu` that don't exist on any mirror and failed the reachability check for every mirror choice. Third-party vendor repos (Docker, NodeSource, VS Code, Kubernetes, etc.) are now left completely untouched — hostname included — and only OS distribution repositories are switched. Their `/linux/ubuntu` paths are normalized to the target mirror's canonical `/ubuntu` (or `/ubuntu-ports`, `/debian`, `/debian-security`). Current-mirror detection now ignores untouched third-party hosts


## [2.24.2] - 2026-12-30

### Fixed

- **Fixed 404 when switching to Aliyun / Tencent Cloud / Tsinghua mirrors (`.../linux/ubuntu`)**: mirror switching only replaced the hostname and kept the original path, so an original path of `/linux/ubuntu` produced a non-existent `/linux/ubuntu` on mirrors that only serve `/ubuntu`. Standard Ubuntu / Debian repository roots (`/ubuntu`, `/ubuntu-ports`, `/debian`, `/debian-security` and mirror `/linux/...` prefix variants) are now normalized to the target mirror's canonical root while third-party repo paths (e.g. Docker's) are left alone; re-selecting the already-matching mirror also repairs a non-standard path instead of short-circuiting with "no change needed"

## [2.24.0] - 2026-12-29

### Added

- **SFTP writes now fall back to sudo elevation on permission denied**: creating directories (single or recursive), creating empty files, deleting, renaming, changing permissions and uploading / overwriting files in root-owned locations such as `/etc/docker` automatically fall back to sudo when the regular SFTP write is denied. Passwordless sudo is tried first; if a password is needed, a prompt asks for it (cached in memory only for the session; a wrong password clears the cache and re-prompts, and cancelling aborts cleanly). Uploads to protected folders stage into `/tmp` first and then elevate into place — overwriting an existing file preserves its owner and permissions, while only new files are created as root. Directories the user can already write to never invoke sudo, so user-owned files are never turned into root-owned ones. When the target host itself is not POSIX-like (e.g. a Windows OpenSSH server running PowerShell), a clear message explains that Linux sudo elevation is unsupported instead of surfacing a shell parse error

### Fixed

- **Fixed SFTP permission failures showing `undefined`**: string rejections from Tauri commands were read via `Error.message` and rendered as `undefined`; every failure toast in the file panel now shows the real reason (permission denied, missing path, etc.)
- **Terminal links now open on Ctrl / ⌘ + click, and Ctrl+C copy works on Windows**: plain clicking a URL no longer navigates away (a hint toast explains Ctrl/⌘+click instead). On Windows, `Ctrl+C` copies selected text to the system clipboard when a selection exists and sends `SIGINT` (`\x03`) only when nothing is selected; `Ctrl+Shift+C` remains copy-only
- **Fixed mirror switching failing with 404 on `help.ubuntu.com/community/UpgradeNotes`**: mirror reachability probing picked up URLs inside apt config comments. It now parses only active source lines (apt `URIs:` / `deb` / `deb-src` and yum `baseurl=`), skips comments, and probes only URLs belonging to the target mirror host

## [2.23.0] - 2026-12-24

### Added

- **Desktop overlay badge now also shows real-time bandwidth**: next to the frame rate, the top-left badge shows the session's actual downlink/uplink traffic (`↓` remote picture, `↑` keyboard/mouse and refresh requests, averaged over the last 3 seconds) with the same definition for RDP and VNC — VNC counts directly on the RFB byte stream, RDP meters through a local loopback relay; frame rate and bandwidth are both settled once per second, so the numbers decay to "静止" (idle) when the session goes quiet

### Fixed

- **VNC large redraws no longer unfold tile by tile**: the locally vendored `vnc-rs` emits a `FramebufferUpdate` round-boundary event (event delivery is now `Notify`-driven and the output queue was raised from 2 to 64, removing the event pump's 1ms/4ms polling); a finished server round immediately requests the next incremental update (pipelining with a 16ms minimum interval and exponential retry backoff from 250ms); after the initial paint, remote-initiated large redraws (≥2% dirty coverage) more than 150ms after the last user input are coalesced across rounds into whole frames (60ms quiet / 160ms max hold, falling back to normal cadence after 700ms of continuous updates), cutting a new-window redraw from 90+ partial frames to about 10 whole frames
- **Fixed macOS Screen Sharing (Apple Remote Desktop) failing after authentication**: `vnc-rs` capped the initial framebuffer at 4K (8,294,400 pixels), rejecting larger 5K / Retina sizes (measured 3648×3314) during `ServerInit` with `Image data cannot be decoded correctly`; the vendored copy raises the cap to 64M pixels (still bounded by 8192 per side) and reports the actual dimensions when a size is rejected
- **Remote desktop connections now prompt when a password is required but missing (or rejected)**: VNC / RDP auth failures carry machine-readable prefixes (password required, username+password required, authentication failed); the frontend first tries the stored password without prompting, then shows a password dialog or username+password dialog (empty submits re-prompt, cancel aborts, up to 3 attempts) and saves the new credentials to the host and keychain. Apple Remote Desktop with no username is explained and the macOS account name is saved back to the host; auth failures no longer auto-reconnect; the new-connection dialog's VNC username / password hints now mention macOS Screen Sharing
- **Smoother VNC remote desktop rendering**: the VNC backend now shares the RDP frame pacing — the hundreds of tiles a server splits one update into are accumulated in the framebuffer and delivered as a single frame instead of painting tile by tile; the event loop was rewritten so it no longer stalls the decoder channel during tile bursts, and incremental refresh requests are now sent once per quiet batch with exponential backoff from 250ms and rate-limited input-triggered refreshes, making first paint and input feedback noticeably faster
- **Fixed RDP keyboard input on Windows 11**: keydown defaults are no longer prevented while an IME composition is active (on Chinese Windows IME this swallowed all input), plus a fallback forwards characters inserted directly without composition events; RDP text input (IME commits / paste) now sends ASCII and control characters as per-character scancodes and only falls back to Unicode keyboard events for non-ASCII characters (Windows servers ignore Unicode events), and releasing an uppercase letter no longer injects an extra Shift press that left Shift stuck on the remote side
- **Fixed keyboard becoming unresponsive after clicking the remote screen**: clicking the Windows native render view stole foreground and keyboard focus (the view became the active focused window), so key messages landed in its window procedure and the WebView never received keydown. The native window procedure now handles `WM_MOUSEACTIVATE` and returns `MA_NOACTIVATE`, keeping focus on the WebView so regular keys, Ctrl combinations and IME commits all reach the remote side after clicking the screen
- **Fixed VNC wheel-scroll crash**: wheel events arriving from the native view's window procedure (UI thread, no Tokio runtime) called `tokio::spawn` and panicked with "there is no reactor running", taking the app down; it now dispatches through the runtime handle stored on the session, and wheel press/release are queued in order
- **Fixed RDP shared-clipboard file paste to the remote**: upstream `ironrdp-cliprdr-native` only snapshots the acknowledged file list, while the Windows server sends Lock before the Format List Response, so pasting on the remote always yielded the previously copied file (or "unspecified error" when that file could not be read); the crate is now vendored locally with the lock snapshot taking the newest pending list, wired in via `[patch]`
- **Fixed integer underflow panic in RDP key handling (dev builds)**: named keysyms (≥ 0xffxx) reaching the no-scancode fallback subtracted the Unicode offset and underflowed (panic in dev, silently dropped key in release)

## [2.22.0] - 2026-12-23

### Added

- **Toolbox "Public Keys" now lets you delete existing authorized keys**: each entry in the existing keys list gains a "Delete" button. After confirmation, the exact line is removed (leading/trailing whitespace ignored; all other lines and comments are kept untouched), and deleting another user's key prompts for sudo elevation as needed. If the file or the target line no longer exists, a notice is shown and the list refreshes. Logins using the removed key are rejected immediately and the deletion cannot be undone
- **SFTP settings gain a download filter (`sftpDownloadFilter`)**: one glob per line (`*` and `?` only, matched case-insensitively against file names, e.g. `*.log`). Matching files are skipped during download without creating a task and a count notice is shown; the filter also applies to recursive folder downloads and cross-pane paste downloads, and no empty folder skeleton is created when every file inside is filtered out. The existing upload blacklist is now labelled "Upload blacklist glob" in settings, with the two applying to upload and download respectively
- **The workbench bottom file dock now appears automatically once connected**: it stays hidden while not connected and shows up after the connection is established; duplicate search and file-panel shortcut buttons were removed from the title bar and the monitor panel header (keyboard shortcuts and in-dock entries remain)
- **Group view gains expand-all / collapse-all, and expanded host rows now have Edit and Delete buttons**: an "Expand all / Collapse all" button sits next to the "Groups" button in the toolbar; hovering a host row reveals Edit (opens the connection editor) and a two-step Delete (also closes any open session for that host)

### Fixed

- **SFTP transfer history is now listed newest first**: the most recently queued task appears at the top, and running tasks are no longer buried under completed ones
- **SFTP inline rename now automatically focuses the input and selects the original name**: fixed the focus failure caused by the rename input living inside a list loop

## [2.21.1] - 2026-12-17

### Added

- **Files and folders now have a "Download to…" entry in the context menu**: it opens the system folder picker to choose a one-off destination for this download — files download directly, folders are replicated recursively (including empty directories), and existing names still get a `(1)` / `(2)` suffix. The default download folder in the toolbar and in settings is left untouched
- **Toolbox "Public Keys" now lets you view existing authorized keys**: click "View existing public keys" to read the target user's `~/.ssh/authorized_keys` (read-only; viewing another user prompts for sudo elevation as needed). Each key shows its algorithm, comment, SHA256 fingerprint and full content with one-click copy; entries with option prefixes or commented out with `#` are labelled accordingly

## [2.21.0] - 2026-12-17

### Added

- **SFTP downloads now support a custom save folder, defaulting to `rhost` inside the system Downloads folder**: the toolbar's "Download to" button opens the system folder picker and remembers the choice, and SFTP settings gain a "Download folder" field (leave empty for the default; supports `~` and paths relative to home, and the folder is created on save). The local file pane's current directory is the download destination, and navigating it also updates the setting
- **Downloading a file or folder that already exists no longer overwrites it; the new copy gets a `(1)` / `(2)` suffix**: naming matches paste and drag-move (`a.txt → a (1).txt`, `a.tar.gz → a.tar (1).gz`, extensionless or dotfiles → `name (1)`; folders follow the same rule). Names reserved by queued or running downloads are counted when a batch is enqueued; pausing, resuming and retrying the same task keep writing to its original path, so resumable downloads are unaffected

### Fixed

- **The Disk IO tab no longer stays stuck on "collecting" on slow links or hosts with many services**: disk read/write sampling now runs on its own exec channel with its own 30-second timeout instead of being bundled into the main collection script where it pushed the whole round past its timeout, and samples are taken every 30 seconds of wall-clock time (independent of the main collection interval; the first sample is taken as soon as the tab is opened). The remote script was slimmed down: one awk per section, and process-level counters are summed by cgroup path on the remote side (output on 4.2 drops from about 90 KB to about 13 KB). The main round timeout is relaxed from 3 s to 10 s and truncated output is still parsed for the lighter sections that arrived first; a heartbeat timeout now puts the collector to sleep until the frontend returns instead of exiting; the disk mount table refreshes on a 60-second wall clock; and the sidebar list and the full list are delivered together while the dialog is open, so the sidebar no longer empties out
- **Container rows in the Disk IO list show container names instead of 12-character short IDs**: when the container name mapping section of the main collection script is cut off on slow links and the cache stays empty, IO sampling now performs a separate lightweight `docker ps` lookup and caches the result (retrying after a 60-second cooldown). Both cgroup v1 `/docker/<id>` paths on CentOS 7 and cgroup v2 paths such as `docker-<id>.scope` resolve to container names
- **Command preview blocks in the AI assistant are readable in light theme**: text and background contrast of command/code preview blocks in light theme was adjusted so the content no longer renders dark-on-dark in light theme

## [2.20.0] - 2026-12-15

### Changed

- **The first RDP screen no longer paints in a row of coarse tiles, and later scrolling or window dragging is no longer capped at 10 fps**: frame batching now has two tiers — normal interaction flushes 3 ms after the last update and waits at most 16 ms; the initial-screen phase (within 8 s of connecting or a resize, or until the full screen has been shown and then quiet for 300 ms) waits 12 ms and at most 100 ms, and flushes on the short cadence as soon as accumulated dirty rectangles cover 85%. The initial phase no longer ends early just because the first update is a full-screen snapshot; it ends only after the full screen has been presented and gone quiet for 300 ms. The 5-second statistics timer no longer cuts a pending batching window short; when the send channel is full, the pending frame is retried after 5 ms instead of sitting in the frame buffer; and if the server has not resent the screen within 300 ms of a resolution change, the blank screen is flushed as a fallback so the view does not stay on stale content
- **Windows scaling switched from GDI HALFTONE to a custom multithreaded bilinear pass**: a scaled blit used to go through `StretchDIBits` HALFTONE and occupy the UI thread for about 28 ms per frame; now each row is split across up to 4 threads into a cached client-sized DIB and then blitted 1:1 to the window, with the sampling tables reused across frames by size. While dragging the window the DIB only grows (25% headroom) instead of being recreated every frame, and `WM_PAINT` with a matching scaling cache also blits 1:1. HALFTONE is only used as a fallback when the cache cannot be created
- **Faster H.264 YUV→RGBA conversion**: chroma terms now come from a compile-time constant lookup table with 32-bit packing, removing per-pixel recomputation and intermediate slice copies
- **macOS presentation reuses `CGColorSpace`** instead of creating one per frame
- **Dev builds are optimized**: `[profile.dev]` sets `opt-level = 2` and `opt-level = 3` for dependencies, so per-pixel loops such as scaling and conversion no longer run unoptimized under `tauri dev`
- **Windows-only code is now covered by CI**: a new workflow runs a Windows-target compile check and the pure-logic desktop unit tests on `windows-latest`

### Fixed

- **Dirty-rectangle merging could leave overlapping rectangles**: a merged bounding box could extend backwards into an earlier rectangle; the old forward-only scan missed it, so dirty coverage double-counted the overlap and could consider the full screen complete too early. It now scans the whole list, with two regression tests
- **Overflow and out-of-bounds writes on very large window sizes**: Windows DIB dimensions and byte sizes now use `i32` with `checked_mul` instead of being truncated to `u16`, and dirty-block copying and rectangle merging compute bounds in `u32`, avoiding out-of-bounds writes and debug overflow panics
- **Removed an unreachable decoding branch**: `Avc420Only::decode_yuv420_into` was never called on the AVC420 path and has been deleted; the platform decoder's `decode_yuv420_into` is unchanged

## [2.19.0] - 2026-12-14

### Added

- **New "Disk IO" tab in the monitor panel**: shows the whole machine's read/write rate and lists the rate of each **systemd service / container**, with sortable columns for service / read / write / total (total descending by default), so it is easy to see who is writing to disk. The data comes from cgroup v2's `io.stat`: readable by ordinary users, no sudo, nothing written on the remote host, and it covers services running as root (nginx, postgres) — `/proc/<pid>/io` denies reading other users' processes, so per-process aggregation would show a wall of zeros. The machine-wide rate only sums whole physical disks and excludes partitions and loop/ram/dm/md, so the same I/O is not counted twice as "disk + partition"
- **The Disk IO tab has an expand button**: it opens a popup with the full service table (not limited to the 12-row sidebar list), with explicit rate units (B/s, KB/s, MB/s, GB/s) instead of the sidebar's compact notation. The full list is only delivered while the popup is open, so the normal frame size is unaffected
- **cgroup v1 hosts such as CentOS 7 can also be monitored per service**: the v1 blkio controller records per-service read/write bytes just as well; when blkio is unreadable or all its counters are zero, it automatically falls back to process-level statistics (mapping services via `/proc/<pid>/cgroup`, taking physical IO from `read_bytes`/`write_bytes`). The UI marks this as "process-level" and states that it only covers processes visible to the current user

### Fixed

- **"This host does not support per-service statistics" is no longer a vague message**: the ability check used "does the `system.slice` directory exist", which lumped three very different situations together — containers (where cgroup namespace isolation hides that directory), non-systemd distributions (which never had it), and cgroup v2 hosts where the io controller was not delegated (a collection failure, not an unsupported host). The cgroup version is now determined from `cgroup.controllers`, and the three kinds of degradation are reported distinctly
- **The native picture area restores the remote pointer shape and no longer leaves a stale cursor**: after entering the desktop page the mouse took a while to behave — moving from the toolbar's hand button into the picture area kept the hand shape. The picture popup's window class had a null cursor and its window procedure never answered `WM_SETCURSOR`, so nothing set the shape while the pointer was over the picture and the system kept the previous window's shape; the remote pointer bitmap was also only fed to the canvas CSS, which the native mode covers entirely, so the crosshair, hand and resize arrows never showed up. The window procedure now takes over the cursor, and the remote pointer shape is delivered to the native view separately (dispatched by the remote kind, scaled with the picture, rebuilt only when the scale changes by more than 0.1%)

## [2.18.1] - 2026-12-14

### Fixed

- **The desktop picture stretched and then snapped back when entering a remote session**: before the first frame arrived the canvas showed a "fill the picture area" placeholder, and the native render view pushed the whole buffer into its client area **without preserving the aspect ratio**, stretching it by 5.9% vertically (the native window measured 1800×983 and only settled at 1792×928 after 266ms). The HUD band above the picture now takes its measured height instead of a constant fallback, and the native view is not mounted until the remote size is known
- **The picture snapped back in a single frame when the toolbar panel collapsed**: the panel content was unmounted as soon as the state changed, leaving the `max-height` transition nothing to shrink, so the scale went from 0.9617 to 1.0 within one frame while the panel was still closing. The panel content now unmounts 260ms later, keeping the collapse independent of the picture
- **Going fullscreen hid the SSH session toolbox too**: the title bar and tab strip were hidden based only on "is the window fullscreen", regardless of session type, while both escape hatches (F11 and the floating toolbar) live inside the remote-desktop pane alone. A terminal session had no way back to Docker / firewall / ports / network, leaving an inescapable dead end. They are now hidden only when the active session is a remote desktop, so terminal sessions keep their title bar and tab strip fullscreen (design doc §7.6 updated)

### Changed

- **The toolbar panel now sits inside the toolbar row**: the picture-quality / resolution / tab panels used to push the picture area down, scaling the whole screen by 3.8% when opening and closing. They now float inside the toolbar row (`position: absolute; top: 0`); across an open-to-close recording of 341 frames, the `.dt-stage` and `.dt-canvas` rectangles did not change in a single sample. The trade-off is that an open panel covers the toolbar and is dismissed with its own × (design doc §13.6 / §13.7 rewritten for the new behaviour)

## [2.18.0] - 2026-12-11

### Added

- **RDP now transfers files** (it did not work at all on macOS before): copy a file on the remote and it lands in the local system clipboard, where ⌘V in Finder saves it; copy a file locally and pasting on the remote fetches it - the same behaviour as Windows RDP. On macOS the clipboard and file support used to land on an upstream stub (Windows ships its own backend, Linux uses `LinuxClipboard`, only macOS was empty), so rhost now attaches the native bridge itself: `NSPasteboard` may only be used from the main thread and the bridge is not `Send`, so the main thread owns it and the protocol stack drives it through `run_on_main_thread`. Files travel through the system clipboard rather than a purpose-built download UI, which means the user picks where they are saved in Finder
- **The RDP clipboard now shows its state**: the toolbar's two one-shot buttons ("clipboard" and "send") are merged into a single "clipboard sharing" toggle that makes it obvious whether sharing is on; when the remote sends files the frontend reports "the remote sent N files (they are in your clipboard)" so there is no need to dig through Finder
- **Remote desktop sessions now have their own tab strip**: a matching tab strip in the desktop toolbar puts switching, renaming and closing within reach of the desktop view, instead of at the top of the window
- **The frame rate of the remote picture is now shown live** in the corner: the number of picture updates per second is settled once a second, which makes it obvious whether a stuttering picture is slow to arrive or slow to present

### Fixed

- **The RDP picture came out wrong across the whole screen, looking like blocks**: the graphics channel used to advertise the default capability set v10.7, which tells the server that AVC444v2 is supported - so the server prefers to send it. That decode path is marked "not verified against a Windows server" upstream (the chroma V placement may be wrong), and the picture was therefore garbled. Only the AVC420 capability set is advertised now (matching motty), leaving the server no AVC444 to choose from (the negotiated capability set went from v10.7 to v8.1 in practice)
- **The "match display" scaling option failed the whole connection**: that option used to be filled with the device pixel ratio (`deviceScaleFactor`, which the stack only accepts as 100/140/180, so a Retina value of 200 made the connection report "invalid configuration"). It is now filled with the DPI scale of the remote session (`desktopScaleFactor`, 100 to 500)
- **The requested remote resolution was not aligned to the H.264 macroblock**: it is now aligned to 16x16 instead of only to an even number
- **The RDP clipboard went dead in both directions when the local clipboard happened to hold a file**: upstream only accepts a file announcement once the channel is ready, and the channel only becomes ready after we have sent a format list - so a first announcement that takes the file path deadlocks: local files cannot be pushed out and remote files cannot be pulled in. A format list is now sent first to bring the channel up, and the upstream response to that list is observed to confirm the remote really accepted it, instead of blindly resending on a fixed schedule
- **A remote desktop session occupied its tab and the picture did not come back once an overlay moved aside**: the picture now returns after the overlay yields, and the toolbar is summoned by a real pointer hover instead of staying on screen and covering the picture
- The desktop frame-rate statistics now come with throughput logging (one receive and one present metric every five seconds) so a stuttering picture can be traced

## [2.17.0] - 2026-12-11

### Added

- **VNC now speaks Apple Remote Desktop authentication**: macOS Screen Sharing and Remote Management use Apple's own scheme (security type 30, with the non-standard `RFB 003.889` version banner), and until now rhost only supported None and the legacy VNC password, so connecting to a Mac's own screen sharing was rejected. The ARD exchange now follows motty's: the server sends Diffie-Hellman parameters, the client derives an AES-128 key and sends the account and password encrypted with it. The account is the user name on the connection - macOS accepts the account's full name, so reaching a Mac's own screen sharing needs no separate VNC password - and a server that does not offer ARD falls back to the previous None/VNC authentication, leaving ordinary VNC servers unaffected
- **Remote desktop now renders natively**: the picture no longer goes through a WebView canvas, it is drawn straight into a platform-native child view inside the main window (an NSView on macOS, a child window on Windows, a GtkOverlay layer on Linux). Every frame used to travel over IPC as a full-screen RGBA buffer, be copied once more on the JS side, and then be scaled in software; now the frame goes directly to the native surface, scaling is left to the platform (on macOS the GPU composites it), and mouse events reach the session without an IPC round trip per move. The keyboard still goes through the frontend, so IME composition keeps working; when the native view cannot be created the app falls back to canvas rendering
- The host list now has a **connection-type filter** (All / SSH / VNC / RDP): until now you could only filter by group or keyword, so RDP and VNC hosts sat mixed in with the SSH ones. The tabs live at the right of the host-count line and work in both the flat and the grouped view (in the grouped view, groups without a matching host are hidden); the filter uses the same rules as the protocol badge on each row

### Fixed

- **Keyboard events were lost under native rendering**: with the native view covering the canvas, the platform layer takes the mouse events, the canvas never sees a mousedown, and the invisible input next to it that collects IME compositions therefore never gets focus - so no key reached the session. The IME field is now focused explicitly when the native view is attached, and key events are forwarded at the window level as a fallback (only when the focus is in neither the IME field nor another input; Cmd/Ctrl combinations still belong to the app), and nothing is sent while the panel is hidden
- An RDP connection failure only reported the useless string "[CredSSP] CredSSP": the stack surfaced the outermost error type and dropped the real cause (credentials rejected, account locked, clock skew with the server, ...) that lives one level down in the error chain. The chain is now expanded and translated into plain language, e.g. "the server rejected the credentials: the account or password is wrong, or the account may not log in remotely"

## [2.16.1] - 2026-12-10

### Fixed

- A newly created RDP / VNC connection showed the **SSH badge** in the host list: the connection type was only written to the saved record, not to the in-memory host object, so the badge fell back to SSH — it looked like the host had been stored as SSH, and only turned into RDP after restarting the app. The connection type is now written back onto the host object, so the badge is correct right away

## [2.16.0] - 2026-12-10

### Added
- The remote desktop picture is now **received incrementally and coalesced per animation frame** (mirroring motty's Present model): a remote sends a few hundred 64×64 tiles right after connecting, and every one of them used to copy the whole screen into the canvas, which saturated the main thread so the picture could not keep up. The wire still only carries the changed rectangles, the buffer accumulates them, and repaints are merged so each animation frame blits the newest state at most once — the initial picture keeps up
- A disconnected remote desktop now **clears the canvas and states the reason**: the last frame used to stay on screen, looking alive while the session was long gone
- Clicking a remote desktop host whose session has dropped now **reconnects**: it used to only focus the dead session, which felt like the click did nothing
- Printable characters are now sent as **the character typed**, looked up in the US keyboard layout (mirroring motty): when the local keyboard layout differs from the remote one, the character the user actually typed comes out instead of whatever the remote makes of the physical key
- Clicking a remote desktop host that already has an open session now switches to that session instead of silently staying on the host list
- The remote desktop now uses the **graphics pipeline with an H.264 decoder**, so Windows 11 translucent windows (the Mica material) render opaque instead of washed out, and the picture is both sharper and smaller over the wire
- A remote desktop can be spread across **all local monitors** when it goes fullscreen: the local display layout is sent to the remote over the display control channel
- Keys still held when the window loses focus are now released on the remote, so a modifier key can no longer get stuck after switching away from a remote desktop
- Double-clicking inside a remote desktop now works. The RDP mouse events carried only "which buttons are currently held", but the protocol expects press and release edges (the `DOWN` flag), so the server never saw a click and could not recognise a double click at all. The pointer state is now diffed against the previous one and sent as proper press/release events, and the wheel is sent as the press/release pair the protocol defines
- Double-clicking a VNC or RDP host no longer opens a second session: remote desktops usually allow only one session per machine (Windows RDP is exclusive per account), so the second connection pushed the first one off and the two kept kicking each other off. A double click now focuses the existing tab instead, and desktop sessions no longer auto-reconnect on a drop
- **RDP now covers more of what a desktop client offers**: clipboard sharing with the remote (per host, and it degrades gracefully — servers without the clipboard channel are detected and the session reconnects with clipboard off instead of dying), the network latency the server reports, the remote mouse pointer shape, Chinese input via an IME-aware input next to the canvas, and a proper "session ended" notice instead of a black screen
- **Remote desktop fixes**: the picture is now transferred in RGBA order — the frame buffer was BGRA while the canvas expects RGBA, so every colour came out with red and blue swapped (a blue desktop looked like a different colour). Desktop sessions no longer trigger the file panel's SSH requests, which produced a "session does not exist" warning on every RDP connect
- The host list now shows a **connection type tag** (SSH / VNC / RDP) next to each host name
- **RDP quality and scaling settings** (mirroring a desktop client's "quality and bandwidth" options): colour depth (32/16/8 bit), quality (sharp = no lossy compression, balanced = less bandwidth), remote scaling (100% or match this display, the latter gives the sharpest text on a Retina screen) and remote resolution (fixed or follow the window, the latter resizes the remote desktop through the display control channel)


- **Jump routing**: a host can now be reached through a bastion host. The home sidebar gains a "跳板路由" page with a route table (target → bastion) that can be started, stopped, edited and deleted; routes survive a restart and are grouped by bastion. Every hop authenticates on its own and verifies its own host key, so a compromised or spoofed bastion cannot silently sit in the middle of a session. A bastion that only offers an interactive shell (no TCP forwarding) is supported through a **terminal relay**: the session is switched to raw mode and an `nc` relay takes over the terminal, so the next hop's SSH handshake runs over that byte stream
- Jump routes are included in the configuration export and import: the exported file carries a `jump_routes` section, and on import the routes follow renamed hosts while routes that point at hosts that no longer exist are dropped
- **Remote desktops (VNC and RDP)**: a host can now be opened as a graphical desktop instead of a terminal. The connection form gains **VNC** and **RDP** types (ports default to 5900 / 3389), the workbench renders a canvas for such sessions and the terminal stays untouched. The picture arrives as changed rectangles only, so an ordinary click sends a few kilobytes rather than a full 1080p frame
- The RDP client speaks TLS with NLA (CredSSP) and delivers changed regions, so a Windows host renders on the canvas just like a VNC one. Keyboard input is sent as PC/AT scancodes rather than Unicode key events, because Windows RDP servers largely ignore the latter — typing into a remote input box now works
- Password fields (login password, private-key passphrase, key import passphrase) now use a masked text input instead of `type="password"`. On macOS the secure text field rejects synthetic keystrokes, which left the boxes refusing input in some cases; the masking and the show/hide toggle are unchanged
- A VNC session can be reached **through a jump host**: the existing jump-route chain is reused, so a desktop server that is only reachable from a bastion needs no extra configuration, and the traffic travels inside the SSH channel instead of in the clear
- The VNC client speaks RFB 3.3/3.7/3.8 with None and VNC authentication and the Tight / ZRLE / Raw / CopyRect encodings; the password is taken from the system keychain (or asked for once) exactly like an SSH password

### Fixed

- Right-clicking inside a remote desktop covered the whole picture in a **flat translucent blue layer** that only went away after clicking elsewhere: macOS WebKit treats a right-click on `<canvas>` as "select this object", so the selection highlight was painted over the entire canvas while the picture itself was fine. The canvas can no longer be selected and any selection left by the gesture is cleared
- The **Disconnect** button in the remote desktop toolbar did not actually close the page: it only dropped the backend, so the session stayed "online", the tab remained and the picture froze on its last frame. It now goes through the session store's close path — the backend is dropped and the page (tab) is closed, leaving the workbench empty state
- Closing a remote desktop tab did not **disconnect the remote session**: it used the SSH disconnect command, but desktop sessions do not live in the SSH session table, so the remote session stayed alive and the next connection to the same host was pushed off by the server with "another user connected"
- The same remote desktop host could end up with **two concurrent connections**: both the panel mounting and the session list watcher could start one, and two concurrent connections make the server drop the first. Only one connection per session is now allowed at a time
- The two remote desktop end-to-end tests **no longer compiled** (their call signatures had drifted); they are fixed and run again

## [2.15.2] - 2026-12-09

### Added

- Public-key authentication in the new/edit connection dialog can now **pick the private key from a file**: the path used to be typed by hand, so a single wrong character was only discovered on a failed connection. A button next to the field opens the system file dialog, starting in the directory of the current value (`~/…` is expanded first); files inside your home directory are stored as `~/.ssh/xxx` so they still expand after moving to another machine
- The toolbox SFTP panel can now transfer whole directory trees recursively: selecting a directory in the context menu offers "上传到远程（递归）/ 下载到本地（递归）", matching how drag-and-drop and the upload button already treat directories. All tasks of a tree share one batch id and produce a single summary when the batch finishes (succeeded / skipped / failed); batches of more than 20 files warn that they will take a while and point at the way to interrupt them
- The SFTP transfer queue gains an **"全部取消"** button, so a large upload or download can be aborted in one click (a destructive action, shown in red on hover)

### Fixed

- "测试连接" only hit the backend for password authentication; public-key authentication and SSH Agent used a frontend mock that looked at the host name only, so a wrong port still reported "连接成功". Public-key authentication now runs the real backend test as well, so an unreachable port or a rejected key is reported as a failure; when the private key is encrypted the passphrase is requested and the test is retried
- With SSH Agent authentication, "测试连接" always returned "连接成功" even though the backend has no agent implementation. It now states that connection testing is not supported for SSH Agent instead of returning a fake result
- Editing a host that authenticates with a public key did not restore its key path: the dialog showed the default path, and saving it overwrote the real private key path. The host's actual key path is now restored

## [2.15.1] - 2026-12-03

### Fixed

- The workbench empty state now lists your **recent connections**: it used to show the first three hosts of the host list (online first), which had nothing to do with what you had recently used. It now uses the actual session history, newest first, skipping hosts that have since been deleted and greying out hosts that are currently offline
- The "本地终端" button in the workbench empty state no longer opens the "新建连接" dialog: it triggered the same action as the "新建连接" button next to it, so either one showed the new-connection dialog. It now opens the **system terminal** (Terminal.app on macOS) in your home directory; the backend accepts an empty path and falls back to the home directory instead of the app's working directory
- The "新建连接" button was removed from the workbench empty state: the global ⌘T shortcut still opens it, and the shortcut hints remain

## [2.15.0] - 2026-12-03

### Added

- Anthropic protocol support for the AI assistant: a new "接口协议" setting switches to Anthropic's native `/v1/messages` API (`x-api-key` auth plus the `anthropic-version` header). Internal messages stay OpenAI-shaped and the protocol layer translates them — `system` becomes a top-level parameter, `tool_calls` become `tool_use` blocks, `tool` results become `tool_result` blocks, multimodal images become `image` blocks, and `content_block_delta` SSE frames are mapped to the same incremental events the OpenAI path emits, so the frontend is protocol-agnostic. The provider dropdown gains an Anthropic preset (auto-switches the protocol and fills the address), and a new "最大输出 Token" setting covers Anthropic's required `max_tokens` (default 8192)
- Batch image export in the Docker toolbox: the image table gains a checkbox column with a select-all header; selected images are packed into **one** tar by a single `docker save` (shared layers are stored once, so the archive is far smaller than exporting one by one), to either a local file or a remote path
- Batch image import in the Docker toolbox: the remote import path field accepts several tar paths (comma / space / newline separated) and loads them one by one — a single failure does not stop the rest, and the summary distinguishes full success, partial failure and total failure. The existing multi-file local import is unchanged
- Tag existing images in the Docker toolbox: a new "打标签" action on each image row takes a full image reference (e.g. `nginx:my-tag`) and runs `docker tag` without copying image layers
- The terminal's vertical scrollbar is now thicker and brighter: the previous 6px dark-grey slider was nearly invisible against the deep-blue terminal background. The track is now 9px with a semi-transparent white slider that brightens on hover and turns brand-blue while dragging; the light theme matches. A faint track remains visible even when there is nothing to scroll

### Fixed

- Switching directories in the SFTP panel could execute a half-typed terminal command: directory sync injects `cd <path>` into the interactive terminal, so if you were part-way through typing (e.g. `ls -la /tm`), the injected command was appended to your input line and submitted, immediately running your partial command. The backend now tracks whether the remote shell sits at an idle prompt (set idle when the prompt refreshes, busy as soon as you type) and **skips the injection** while busy, showing "终端有未回车的输入，已跳过目录同步（按 Enter 或 Ctrl-C 后恢复）". Switching directories while a command is still running no longer interferes either

### Documentation

- New "AI 助手总体设计" document: explains that the assistant is a hand-written protocol layer (no Agent framework or LLM SDK), the split of responsibilities between frontend and backend, the mapping for both upstream protocols, the Agent loop timing, the four permission gates (tool classification / session permission level / high-risk rules / allowlist) and the five anti-hallucination defences (tool_call receipts, explicit refusal instructions, same-round mutual-exclusion detection, forced `tool_choice`, success signals, and result feedback off by default)

## [2.14.1] - 2026-12-02

### Fixed

- Selecting text in the toolbox and releasing the mouse outside the dialog closed it: dragging a text selection in container logs, system logs or container details and releasing beyond the dialog used to close the whole toolbox (or the container details view) and discard the selection. The backdrop's `@click.self` handler was the cause: when press and release land on different elements, the browser dispatches `click` to their common ancestor — the backdrop — which was treated as a click on empty space. Closing now requires the press itself to happen on the backdrop, so a drag that leaves the dialog no longer closes it, while a plain click on the backdrop still does. The container details dialog is fixed the same way

## [2.14.0] - 2026-12-01

### Added

- Host list ordered by recency: the host list is now sorted by last save time, newest first. Hosts you have just added or edited appear at the top instead of at the bottom, where they used to sit in the order they were first written to `connections.json`. The timestamp comes from the already-persisted `updatedAt` field, which the backend refreshes on every save; the frontend now mirrors it for newly added, edited and freshly detected hosts, so the order during a session and the order after a restart agree. Entries with an identical timestamp (e.g. one batch import) fall back to sorting by name, so the order never shuffles between renders. The grouped view and the "Hosts" tab of the workbench sidebar use the same ordering, so switching views never makes hosts jump around

## [2.13.0] - 2026-12-01

### Added

- Container details and mounts: the Docker container list gains a "Details" view showing the full container ID, image, state, ports, creation time and every mount — kind (bind / volume / tmpfs), host path or volume name → container path, with read-only mounts marked. Mounts come from `docker inspect --format`; on older daemons that do not return mounts the view says the container has none. The list script timeout is raised from 12 s to 30 s; with hundreds of containers the mounts section may still not finish, in which case the toolbar shows "mounts not fully read" instead of presenting missing data as "no mounts". The search box also matches mount source and destination paths
- Container log filtering and follow: the log panel gains a filter box that works like `docker compose logs -f | grep` — space-separated terms must all match (case-insensitive), a `!term` excludes lines containing it (e.g. `error !healthcheck`), Esc clears it, and the header shows "hits X / Y lines". Ticking "Follow (-f)" re-reads the latest tail window every 3 seconds, scrolls to the newest line only when the view is already pinned to the bottom, pauses while the page is hidden, and only uses an already-cached sudo password — if privileges are missing, following stops instead of prompting again. Copy and download act on the filtered view

## [2.12.2] - 2026-11-25

### Fixed

- On Windows, opening the toolbox in its own window either showed a blank window or did nothing at all when the button was clicked — both were the same deadlock. `open_toolbox_window` used to be a synchronous command, but messages from the frontend `invoke` are dispatched by WebView2's `WebMessageReceived` callback, which runs on the main thread. The synchronous command therefore created a second WebView2 controller from inside that callback, while the controller's own completion callback had to wait for the callback to return — mutual wait. The command is now `async`: it runs on an async thread and `WebviewWindowBuilder::build()` posts window creation back to the event loop, so the main thread performs it in the normal message pump (window creation measured at roughly 220 ms). Windows are still created on the main thread, so cross-platform behaviour is unchanged. The previous workarounds for the blank surface (a 1 px resize nudge, a re-show after 0.8 s) are removed
- Window creation now emits step-by-step log entries (event `toolbox.window.open`, `kv.stage` being `enter` / `focus-existing` / `build-begin` / `build-done`). If the button ever appears to do nothing again, a `build-begin` without `build-done` points straight at WebView2 controller creation

## [2.12.1] - 2026-11-25

### Fixed

- Opening the toolbox in its own window showed an entirely blank window on Windows. A window created visible while the app is already running does not always get its first WebView2 paint — the frame and title bar are there but the content area stays empty until the window is moved or resized. The window is now created hidden, shown about 180 ms later and given a 1 px resize nudge, which forces that paint (Windows only; the main window is created during setup and never had the problem). The builder also sets the background colour up front, so a not-yet-painted surface no longer flashes white
- The detached window no longer waits for the config before rendering: it used to mount only after `loadAppConfig()` resolved, so a slow, failing or stuck config IPC left it blank. It now adopts the session, shows the toolbox and paints right away (theme comes from the first-frame injection), then hydrates settings with a 3 s cap
- Besides, if the script never loads or mounting throws, the window now shows a diagnostic panel (boot injection state, user agent, captured errors) instead of a blank surface, so the failure can be reported precisely

## [2.12.0] - 2026-11-25

### Added

- Deleting and moving now ask first: the delete dialog names the side (local/remote), the number of items and the first few names, spells out that folders go with everything inside them, and says the operation skips the trash and cannot be undone (red "Delete" button); the move dialog (cut + paste) states the target folder, the item count and the auto-renamed names, and on a cross-side move adds that the source is deleted once the transfer succeeds. Cancelling the move keeps the clipboard so it can be pasted elsewhere
- Drag to move: grab a file row, a folder tile or a node in the directory tree and drop it on another folder in the same pane (or the tree), then confirm in the dialog. Dragging an unselected row moves just that row, dragging any row of a multi-selection moves the whole batch, and a tree node moves one folder. While dragging, the source dims, the drop target gets an outline and a small label follows the cursor; `Esc` or losing window focus cancels. Dropping a folder into itself or its own subtree is refused, and the other side never lights up as a target — that would mean "transfer, then delete the source", so use cut/paste instead. Name collisions are auto-renamed (`a.txt` → `a (1).txt`, same rule as paste) and the dialog shows the names that will actually land
- The toolbox can be opened in its own window: the dialog header gained an "open in a separate window" button. It builds a real second window (native title bar, 1040×720, resizable) that loads the same bundle but only mounts the toolbox — no tab bar, sidebar or terminal — and runs the commands against the same SSH session without duplicating it. Clicking the button again for the same session focuses the existing window instead of opening another; different hosts can each have their own. If the session goes away (tab closed, reconnect with a new id) the window says so and closes itself; theme, accent colour, terminal palette and the key list all follow the main window's settings

## [2.11.1] - 2026-11-20

### Added

- Batch delete now shows progress: deleting several files at once floats a progress bar (counted per item) and the item currently being removed at the bottom left of the file pane, with a "Stop" button that keeps what is already gone and leaves the rest selected; a single quick delete only shows it when it takes longer than 250 ms, so nothing flickers

### Fixed

- Editing a remote file in an external editor (VS Code and friends) and opening it again showed the previous content: reopening now reconciles with the remote instead of reusing the old copy — if the remote changed while the copy holds no unwritten edits it is fetched again; if the copy does hold an unwritten save that save is written back first (and a remote that also changed still asks before overwriting); a copy removed by temp cleanup is rebuilt instead of opening an empty buffer that would wipe the remote file on save
- A same-named copy left behind without any tracking record (from a previous run or an interrupted write-back) is now backed up as `<name>.rhost-prev` before being rebuilt from the remote, with a notice, instead of silently dropping edits that may never have been written back
- The webview throttles timers while rhost sits behind the editor (most visible on Windows): returning to the foreground now runs an extra detection pass immediately, so saves no longer wait for a throttled timer

## [2.11.0] - 2026-11-20

### Added

- The toolbox entry is now a card grid: the eight tools (Docker, Firewall, Ports, Network, Public key, Logs, Time, Software sources) wrap into rows as the window is resized, each card naming the tool and describing it in one line; clicking a card opens the tool and "All tools" returns to the grid, so a new tool only adds a row instead of squeezing a tab strip
- "Check for updates" on the About page now really works: it reads the latest GitHub release, compares it with the running version and reports "already up to date", the new version with its release date plus an "Open releases page" button, or the concrete failure reason with a manual link; it only answers whether a newer version exists, and never downloads or installs anything

### Changed

- Shortcut defaults and hints follow the host platform: macOS keeps ⌘ while Windows / Linux use Ctrl (⌘⇧T ↔ Ctrl+Shift+T), across the title bar, the terminal and SFTP context menus, the command palette, the empty-terminal hints, the settings keycaps and the new-connection footer; a config still storing ⌘+X is rewritten to Ctrl+X on first start on Windows / Linux
- Removed the About page's placeholder update settings ("Check for updates automatically", "Update channel") and its "View changelog" button: the two settings were only persisted and never read
- Removed the bell button left of the settings gear in the title bar: it only opened the bottom log panel, duplicating the dock toggle and suggesting notifications that never arrived

## [2.10.0] - 2026-11-19

### Added

- New "Network" tab in the toolbox: one read-only pass collects interfaces, addresses, routes and DNS, with search across every field, hit counts and one-click address copy; prefers iproute2 and falls back to `ifconfig` + `route` (macOS `netstat`) when `ip` is missing — no root, no config changes
- The network card in the monitor panel can switch the sampled interface: with more than one interface, pick the default-route one, a specific interface, or the "all interfaces" aggregate; switching clears that session's chart history
- New "Export hosts" button on the hosts page: exports all hosts and groups to an encrypted JSON file (`scope=hosts`, password entered twice, at least 6 characters), unaffected by the current search or group filter

### Fixed

- The monitor panel's auto-refresh icon no longer spins forever; colour alone indicates on/off and the tooltip names the current state
- The terminal connection banner's progress and slide animations now run on transform / opacity composite layers instead of triggering layout every frame, and are disabled when the system asks for reduced motion

## [2.9.0] - 2026-11-18

### Added

- The toolbox "Time" tab can now set the timezone: pick from a searchable list of common zones, with the name validated and the previous config backed up before writing; changes take effect immediately, and read-only platforms only get a hint
- New "Software Sources" tab in the toolbox: detects apt / yum distributions, lists preset mirrors with reachability and latency probes, switches to a mirror in one click while keeping a backup, and can restore the latest backup at any time; backups live in `/etc/rhost/mirror-backup/<timestamp>/`, and writes are restricted to `/etc/apt/` and `/etc/yum.repos.d/`

### Fixed

- The Docker container terminal had no context menu: it now behaves like the main terminal with right-click copy / paste / clear / select all, honouring the "right-click action", "paste guard" and "trim on copy" settings
- The "connecting to container…" hint lingered after the Docker container terminal opened: it is now erased in place instead of staying in the scrollback

## [2.8.0] - 2026-11-14

### Added

- New "Time" tab in the toolbox: reads the remote clock and timezone, probes chrony / ntpd / systemd-timesyncd service state, sync offset and time sources, and can install chrony, replace time sources, step the clock immediately and start/stop services; the previous config is backed up as `.rhost.bak`, while macOS only points to System Settings
- Server time in the bottom status bar: ticks every second and resyncs once a minute, paused while the bar is hidden or the session is offline
- New "Networks" sub-view in the toolbox Docker tab: name, driver, subnet / gateway, connected containers and scope, with create (driver / subnet / gateway) and delete; Docker's built-in networks cannot be deleted
- New "Volumes" sub-view in the toolbox Docker tab: name (anonymous volumes labelled), driver, mountpoint and creation time, with create (driver defaults to `local`) and delete
- The container / image / network / volume lists can be sorted by clicking a column header (click again to reverse) and resized by dragging the header divider; width changes borrow from or return to the columns on the right

### Fixed

- Toolbox error notices and delete confirmations now have a close button in the top-right corner

## [2.7.0] - 2026-11-12

### Added

- The hosts page and the groups page are merged: a "Groups" button in the top-right toggles between flat and grouped views, sharing the same hosts, groups and search box
  - In the grouped view, expanding a group lists its hosts (name, user@address, online state) and clicking a host connects directly; groups matching the search expand automatically and show only matching hosts
  - The flat view gains a group dropdown that narrows results together with the keyword search; hovering "→" on a group row jumps straight to that group
  - The old "Groups" navigation entry is gone, and a previous navigation state is migrated to the hosts page
- A host can now be opened multiple times: each click creates an independent tab, with terminal buffers and metrics caches isolated per session
- The distribution name detected from MOTD is written back to the host record, replacing the placeholder set at creation time
- Double-clicking a file in SFTP opens it in the editor by default (same for local and remote panes; double-clicking a directory still enters it); the context menu "Edit" and `⌘↵` do the same, and multi-selection opens in batch

### Fixed

- The monitor panel CPU usage occasionally dropped to zero: a restarted collector now reuses the last valid value instead of reporting 0% with no previous sample
- The always-on status pulse ring now animates on the compositor, cutting idle CPU from about 30% to about 7%
- Text selected outside the terminal can be copied normally (page-level `⌘C`), while selections inside the terminal still use xterm's own copy
- WebKit's built-in auto-fill / show-password icons no longer overlap the app's own eye button in password fields; the system decorations are hidden

### Changed

- Sessions are no longer restored across restarts: every launch starts from the host list

## [2.6.0] - 2026-11-11

### Added

- A new "Logs" tab in the toolbox: automatically detects the log source for the distribution (journald first, then `/var/log` text files, and the unified log on macOS) and reads the last N lines
  - Filter by keyword, level and time range, sort by time ascending or descending, and follow in real time
  - The time range is entered as plain text `YYYY-MM-DD HH:MM[:SS]`; journald trims server-side via `--since/--until`, while file sources and macOS filter by line-leading timestamps within the loaded window
  - Copy the currently visible content or download it as a local file; the log path (restricted to `/var/log/`), line count and time format are all validated by the backend
- The SFTP file list gains a grid view: a title-bar button toggles between list and grid and remembers the choice. The grid shows large icons above centered names as tiles that wrap to the pane width; sorting, multi-select, double-click, context menu and inline renaming behave exactly as in the list view

### Fixed

- Switching directories in the SFTP panel no longer echoes the injected `cd` into the terminal: the old prompt is erased in place and the new one lands on the same line, while commands typed manually still echo normally

## [2.5.1] - 2026-11-10

### Changed

- Lower startup memory: backdrop-filter (frosted glass) is disabled on non-macOS platforms, cutting WebView GPU process private memory on Windows from about 508 MB to about 228 MB with no visual or interaction change
- The new-connection, settings, group, palette and toolbox modals plus the AI chat panel are now lazy-loaded on demand: the main JS bundle drops from about 1302 KB to about 754 KB; unopened modals no longer keep DOM resident, reducing startup DOM nodes from about 4692 to 3717 and the JS heap from about 7.2 MB to 5.2 MB
- Terminals using the WebGL renderer only hold a GPU context while their tab is active and the workbench is visible; the context is released when hidden and rebuilt when shown again

### Fixed

- First-open initialization of lazy-loaded modals (search-box focus, font and editor candidate refresh) now runs after mount, fixing focus and list refresh being skipped due to initialization timing

## [2.5.0] - 2026-11-10

### Added

- Toolbox: a new title-bar entry (enabled once a host is connected) that gathers firewall, port, public-key and Docker management in one modal
  - Firewall: detects ufw / firewalld / iptables, shows status and rules, and supports adding / removing rules and enabling / disabling the firewall (the current SSH port is allowed automatically when toggling)
  - Ports: probes listening ports via ss → netstat → lsof and enriches rows with process, user and Docker container names (including docker-proxy published ports); the root view shows ports of all users
  - Public keys: appends a local key to the target user's authorized_keys, deduplicated and keeping the original file
  - Docker: container and image lists, start / stop / restart / remove, image pull / tag / remove; container log copy and local download; an interactive terminal inside a container (dedicated SSH channel + PTY); image tar import / export (remote paths, or local files / folders relaying over SFTP); a visual editor for `data-root` and `registry-mirrors` in daemon.json
  - Root operations elevate on demand: passwordless sudo is tried first, then a password prompt; the password only travels over stdin and is never logged
- The save preview on the Docker config page is now an editable daemon.json editor: other keys such as `log-driver` can be added or removed directly and the edited content is what gets saved. Editing the form afterwards syncs the matching keys, and the edit can be reverted to the generated content. The backend validates the JSON structure and the `data-root` / `registry-mirrors` values before saving
- Host cards now show the group they belong to

### Fixed

- Selecting text in the new-connection modal and releasing the mouse over the mask no longer closes the modal: only clicks that start on the mask count

## [2.4.2] - 2026-11-07

### Fixed

- The docker memory / docker CPU presets in the "Run command…" panel disappeared: the presets existed only in the frontend defaults, and any settings save made the backend write an empty array based on its own defaults, which then overwrote the frontend presets on every launch. The first launch after upgrading re-seeds them when the list is empty (existing custom commands are kept), and later deliberate deletions stay deleted
- Metrics occasionally fell back to 0 or "waiting for collection" when a collection round failed: a failed round now keeps the previous frame, and a missing or empty section (CPU, load, memory, network, disk, processes) reuses that section's last valid value

### Changed

- The disk mount-path table now refreshes every 30 rounds (about 60 seconds at the default 2-second interval), cutting remote df overhead; the first frame is still collected immediately

## [2.4.1] - 2026-11-07

### Fixed

- Saved passwords on Windows and Linux did not survive a restart (and so had to be re-entered after every upgrade): the keyring dependency did not enable any platform backend, so builds shipped the non-persistent mock backend where writes appear to succeed but live only in memory. Windows Credential Manager and Linux Secret Service (GNOME Keyring / KWallet) are now enabled; one more password entry after upgrading, then reinstalls and upgrades keep it. Headless systems without a Secret Service provider still fall back to prompting

## [2.4.0] - 2026-11-06

This release tightens interaction and appearance: quick connect returns as a dialog, the home title bar keeps a permanent way back to the workbench, the light theme was rebuilt on neutral greys measured from FinalShell with a proportional UI font, and the in-app version now comes from the running binary.

### Added

- Persistent "Back to workbench" button in the home title bar, so returning no longer requires picking a row from the session history
- Dimensional document icon in the file list: the folded corner now reads, and both themes share one set of neutral overlays
- Keychain read/write evidence events (ipc.keychain_read / ipc.keychain_write) recording exit status and secret length - never the secret - to diagnose "password required again after an upgrade"

### Changed

- Quick connect is a dialog again instead of a tab: it no longer occupies a tab slot, and search plus recent-first ordering behave as before
- The sidebar and About card read the version from the running app (Cargo package version plus debug-build flag) instead of the hard-coded 0.1.0, and packaged builds no longer label themselves as a development build
- Light theme backgrounds, panels, borders and text moved to neutral greys, dropping the blue radial wash behind the body; UI text switched to a proportional font (the terminal keeps its own palette and monospace font, size still 13px)

## [2.3.0] - 2026-11-06

This release centres on the monitor pane: processes now report their docker container and come with a sortable popup, while metric collection became incremental so the pane no longer shows bogus 0% / N/A frames.

### Added

- Process → container attribution: the process table resolves each PID's docker container name via cgroup; non-container processes stay blank
- Process popup: sortable by CPU / memory / image name, with one-click copy for PID and container name; the full process list is streamed only while the popup is open and falls back to the Top list once closed
- Per-host test-connection timeout: upper bound for the "Test connection" button (default 30s, 0 = unlimited)
- The "+" in the tab bar now opens a Quick Connect tab, and a new home button returns to the host list
- File list column widths are drag-resizable and align exactly with the rows

### Changed

- Lighter metric collection: docker container names are queried only on first run or when an unknown container appears; the cgroup scan is incremental per round with a full scan every 40 rounds
- Bad-frame protection: frames that timed out mid-output or lack CPU/memory sections are dropped, so the pane keeps the last valid frame

### Fixed

- Disk table in the narrow left pane: available/total values overlapped the usage column and digits were hidden behind the progress bar; process names missing at small widths
- File list column-width dragging (misaligned after a drag, unable to snap back)

## [2.2.0] - 2026-11-05

### Added

- Per-host SSH connect timeout (covers TCP connect + handshake + auth; default 30s, 0 = unlimited)
- Preset command templates: "内存" / "CPU" docker stats read-only queries
- Disk table paths can be drag-panned horizontally, show the full path on hover, and copy on click

### Changed

- Files pane: light theme white canvas / grey header strip / zebra rows / light-blue selection / 3D golden folder icons (FinalShell look)
- Left monitor pane: green CPU and peach memory/swap bars, blue process header with blue-grey zebra, orange/green network curves, mint available-space disk bars
- Window tab bar: light-grey strip with white rounded tab pills and a blue active underline

## [2.1.1] - 2026-11-05

### Fixed

- SFTP upload/download no longer fails to build on Windows: the local file mtime and permissions are now resolved in a cross-platform way (MetadataExt on Unix, SystemTime on Windows), and Windows no longer writes back POSIX permission bits

## [2.1.0] - 2026-11-05

This release completes the remote host workbench: the Files (SFTP) pane, server monitoring and the host list are fully built out, the terminal look (palette / fonts / background image) is fully customizable, and a global command palette with user-defined command templates is added.

### Added

#### Files (SFTP)

- Dedicated "Files" tab with a path bar and a centered toolbar; the remote directory tree loads lazily and stays in sync with the file list; the list gains a type column and splits owner / group into two columns
- Drag-and-drop upload (including recursive folder upload) and recursive directory download
- Permission dialog: three scopes × read / write / execute checkboxes with a live octal and rwx preview
- Open remote files in an external editor and write changes back on save, with batch editing; editors can be picked from the system or specified by path
- Transfer ledger and a floating transfer-records popover: progress, speed, pause / resume, retry on failure and "open directory"
- Configurable transfer behaviour: chunk size, resume check and post-completion hash verification, global / per-host concurrency, global and per-task rate limits, retry count and interval, session idle timeout, overwrite policy, metadata preservation, file blacklist and hidden-file display

#### Terminal appearance

- Terminal palettes expanded to multiple schemes × light / dark (follow the UI / always dark / always light), default deep blue
- Background images from built-in wallpapers or local files, with opacity, blur and an average-colour wash underneath
- Bundled monospace fonts DejaVu Sans Mono / Liberation Mono / JetBrains Mono (300–700) with their licences, CJK glyphs resolved through an explicit fallback chain; defaults are 14px, line height 1.25 and a block cursor

#### Productivity

- Global command palette (⌘K): built-in commands plus user-defined "command templates" maintained in Settings → Command Templates; selecting one writes it into the active terminal and executes it, with multi-line commands submitted as a bracketed paste
- Shortcuts settings page: click any binding to re-record, Esc cancels, remapping takes effect immediately
- New blank terminal window: double-clicking a host connects into that window

#### Connectivity and integration

- External bastion connections: parse external links to open a new local session, support single-channel / SFTP-only sessions, keep passwords in memory only
- SSH key management now generates real keys via ssh-keygen (ED25519 / RSA / ECDSA) with fingerprints and metadata stored
- Host metrics collection and monitoring pane: CPU / memory / network / disk / processes / GPU, collection interval configurable (2s by default)
- Tunnels disconnect automatically on idle timeout
- Session log entry point added; demo mock host data removed

### Changed

- Layout swapped left / right: the monitoring pane moves to the left rail and the host list joins the right-hand tabs; the legacy Inspector and sidebar components are removed
- The connection panel (MOTD) no longer shows this application's branding and keeps only server status
- Echo of injected commands is stripped locally by content, removing the duplicated echo in prompts
- On narrow windows (≤1180px) the right rail becomes an overlay so the host list stays reachable

### Fixed

- Terminal background image not visible: class name clashed with the xterm root element, and the instance backdrop covered the image layer
- The Save button stayed disabled after changing a background image or toggling an inline switch: dirty detection missed settings without their own row
- Font preview now uses the terminal background colour and correctly overlays the background image
- The title bar notification button no longer shows a fake toast; real notifications are used instead

## [2.0.0] - 2026-10-15

This release is centered on **a full AI assistant**: Rhost evolves from a pure SSH terminal manager into a remote host workbench with a built-in AI assistant, supporting conversational terminal operations, Plan-and-Act task planning and multimodal input.

### Added

#### AI assistant

- Complete AI assistant: streaming chat, Markdown and code rendering, code blocks with line numbers plus insert-to-terminal / execute buttons
- Message actions: copy and regenerate for assistant messages; edit-and-resend, copy and delete for user messages
- Reasoning visualization: the thinking process is collapsed independently with a "Thinking…" pulse animation and can be expanded / collapsed manually
- Multimodal input: add image and text file attachments by picker, paste or drag-and-drop
- Chat outline navigation: jump quickly within long conversations
- Context injection: AI skills, rules and cross-session memory injected into the system prompt, with per-file toggles, injection budget control and settings-panel management
- Terminal toolset: read-only tools (read file, list directory, system info) run automatically without approval; file edits and command proposals require user approval, with automatic backup before edits and rejection of critical system paths; built-in high-risk command detection
- Command output feedback toggle (off by default to keep the zero-feedback privacy boundary); when enabled, the AI can perceive execution results and act autonomously over multiple steps
- Plan-and-Act task planning: the model drafts a plan for complex tasks, executes it step by step after user confirmation with live per-step status; failed steps can be retried, skipped, aborted or re-planned; a plan converges early once the goal is met or the remaining steps become infeasible
- File upload / download tools: the AI can perform SFTP transfers directly, with a 64MB size pre-check and a clear error guiding users to the SFTP pane when exceeded

#### Workbench and UI

- Right panel: a combined layout for recent sessions, server monitoring and the AI assistant, with a collapsible icon rail kept in sync between the home page and the workbench
- Recent sessions and quick connect: successful connections are recorded automatically and can be reconnected with one click
- Cross-platform title bar adaptation: native traffic lights and custom-drawn buttons are switchable

### Changed

- AI module settings (including API keys) are stripped from configuration import / export
- Release builds disable the WebView native context menu and default shortcuts to avoid overlapping the custom menu; debug builds keep the debugging shortcuts
- Terminal command execution no longer discards output on timeout — partial stdout / stderr already received is preserved
- The API key input supports show / hide toggling
- Large-scale documentation site and README build-out: guides, design documents and architecture decision records (ADRs)

### Fixed

- Residual `/tmp/.ri-*` scripts from AI terminal execution are cleaned up when a session disconnects
- The tab bar enables drag scrolling and the grab cursor only when tabs actually overflow

## [1.0.0] - 2026-10-08

First public release: a cross-platform SSH remote host manager built with Tauri + Vue 3.

### Added

- Core SSH terminal: multi-tab session management with terminal font and cursor settings applied live
- SSH port forwarding: local, remote and dynamic modes
- SSH automatic reconnect on disconnect plus a startup animation
- SSH host key verification (TOFU) with a fingerprint confirmation dialog
- Tab bar context menu and tunnel configuration
- Host groups, key management and home view switching
- Configuration import / export (mandatory PBKDF2-SHA256 + AES-256-GCM encryption)
- SFTP transfer queue: collapsed progress summary and state persisted across restarts
- Custom MOTD ASCII logo
- A complete application logging system
- Settings dialog and the full set of application icons

### Fixed

- Fixed a remote prompt missing the username

[2.0.0]: https://github.com/fuuhoo/rhost/compare/v1.0.0...v2.0.0
[1.0.0]: https://github.com/fuuhoo/rhost/releases/tag/v1.0.0
