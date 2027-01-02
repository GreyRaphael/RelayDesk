# 更新日志 (Changelog)

## v0.9.0

发布 **RelayDesk v0.9.0**（2027-01-02）—— 支持真正的 **无画面 `Ctrl-only` 单通道远程终端与文件传输**（参考 RustDesk 架构思路），同设备可同时打开独立「远程桌面 + 远程终端 + 文件传输」多标签页，并将主页设备行升级为**点击直连远程桌面 + 右侧 `⋮` 三竖点子菜单**。

> **升级提示**：
> 1. 通信协议版本号保持 `v3`（桌面连接与 `v0.8.x` 兼容）；**使用无画面独立终端与文件传输时，需将中继服务端及被控端同步升级至 `v0.9.0`**（旧版服务端会收到明确升级提示）；
> 2. Windows 端观看远程桌面仍依赖同目录必选 `relaydesk_ffdec.dll`，但独立终端与文件传输会话**完全不加载解码器**，无该 DLL 或无显卡/无头 Linux 服务器均可直接使用；
> 3. 本版同时包含 `v0.8.3` Linux CI `cli_shim.rs` 编译告警修复（`2cd99a8`）。

### 无画面 `Ctrl-only` 单通道会话（`ef8aaac`）

- **协议与中继服务端（`relaydesk-proto`、`relaydesk-server`）**：新增 `SessionMode`（`Desktop` / `Terminal` / `FileTransfer`，默认 `Desktop`，全部以 `#[serde(default)]` 扩展到 `CreateSessionRequest`、`CreateSessionResponse`、`SessionInvite`、`DirectHandshake`）；服务端对非桌面会话仅需 `ctrl` 通道即完成配对与回收，并直接以 `HTTP 400` 拒绝 `ch=video` 连接。
- **传输层、Host 与 Viewer（`relaydesk-core`）**：`DualSessionTransport.video` 改为 `Option<FrameChannel>`，局域网直连与 WSS 中继在非桌面模式下均只建立单条 `ctrl` 连接；Host 端跳过屏幕采集、编解码、输入注入、防偷窥黑屏与剪贴板监听（直接进入 `run_host_control_only_session`）；Viewer 端跳过 `PrewarmedDecoder`（不加载 `relaydesk_ffdec.dll` / MediaCodec / VA-API）、解码线程、ABR 与视频卡死看门狗。

### 同设备多标签页与独立全幅视图（`74a4c27`）

- **按 `(target_key, mode)` 去重的多标签页模型**：同一台设备可同时打开独立的远程桌面、远程终端与文件传输标签页；顶部标签栏新增模式图标（显示器 / 终端 / 文件夹）便于区分，独立会话绝不触发系统键捕获或视频流暂停逻辑。
- **无画面独立会话视图**：`Terminal` 模式直接全幅挂载远程 PTY 并自动开终端；`FileTransfer` 模式将文件面板全幅展开（无 380px 侧栏、遮罩与关闭按钮）并自动拉取目录；Android 硬件返回键按层级收起文件弹窗/重命名/新建目录并返回设备列表。

### 主页交互升级（`2b51505`）

- **整行点击直连 + 右侧 `⋮` 三竖点子菜单**：覆盖「收藏与最近使用」「我的在线设备」「局域网发现的设备」三组；点击设备左侧信息区直接连接/切换远程桌面，右侧 `⋮` 弹出顶层浮层子菜单（桌面端居中卡片支持 `Esc` 关闭，移动端为底部面板，避免分组卡片 `overflow_hidden` 裁切），提供「连接/切换至远程桌面」「远程终端」「文件传输」三项操作。
- **离线态与 PIN 透传**：已知离线设备隐藏 `⋮` 并禁用行点击；设备行展示当前已打开的模式小徽标；局域网设备未保存 PIN 时通过 `⋮` 选择终端或文件传输会将目标 `SessionMode` 一并传入 PIN 弹窗。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.9.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（**建议同步升级**以支持无画面 `Ctrl-only` 单通道终端与文件传输；随包附带 `LICENSE`） |
| `relaydesk-app-v0.9.0-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：含无画面独立终端/文件传输、三竖点子菜单与同设备多标签页；桌面观看内置必选 `relaydesk_ffdec.dll` 与 `LICENSE`） |
| `relaydesk-app-v0.9.0-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.9.0`：含无画面独立终端/文件传输、三竖点子菜单与 `cli_shim` Linux clippy 修复，随包附带 `LICENSE`） |
| `relaydesk-app-v0.9.0-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.9.0`：支持无画面独立终端/文件传输与底部三竖点连接面板，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.8.3

发布 **RelayDesk v0.8.3**（2027-01-02）—— 聚焦桌面输入体验、按天轮转日志与 Windows CLI 可靠性：PC 控制 PC 统一采用远端输入法并默认开启前台作用域系统键捕获，完善 `Win+*` / `Ctrl+Space` / `F10` / `Alt+F4` / 小键盘扫描码注入，新增 `config.json` 与设置页日志级别热更新，并将默认日志改为按天轮转文件（保留 7 天）且修复 `--host-only` `Ctrl+C` 退出问题。

> **升级提示**：
> 1. 通信协议保持 `v3`（与 `v0.7.3–v0.8.2` 服务端及客户端完全兼容，VPS 无需重部署）；
> 2. Windows 客户端仍依赖同目录必选 `relaydesk_ffdec.dll`（与 `v0.8.0–v0.8.2` 完全一致）。

### 输入捕获与日志改进

- **Windows 特殊按键捕获与小键盘注入（`3f7e703`）**：PC 控制 PC 统一使用远端输入法（移除本地 IME 接管分支），会话聚焦且无遮挡时默认开启系统键捕获；扩展 `WH_KEYBOARD_LL` 捕获 `Win+*`、`Ctrl+Space`、`Alt+Tab`、`Alt/Ctrl+Esc`、`Alt+F4`、`F10`、`PrintScreen`，并以 128 位原子位图追踪防卡键；Win10 被控端小键盘数字键与小数点改用硬件扫描码注入，正确响应远端 NumLock；映射 `VK_CANCEL/Cancel` 至 `Pause`，并过滤桌面未配对 `key-up` 事件。
- **`config.json` 与设置界面日志级别热更新（`a20f655`）**：在 `AppConfig` 新增 `log_level` 字段（默认 `info`，支持 `Off`/`Error`/`Warn`/`Info`/`Debug`/`Trace` 并兼容自定义 `RUST_LOG` 表达式），通过 `PlatformBridge` 与 `AppState` 支持运行期实时热更新（含 Windows 服务重载），并在桌面设置页新增 6 档日志级别切换。
- **默认按天轮转文件日志与 `--host-only` Ctrl+C 修复（`09c4e15`）**：新增 `logging.rs` 实现默认按天轮转文件日志（`<config_dir>/logs/relaydesk-YYYY-MM-DD.log`，保留最近 7 天）及 `--log-output` 参数；修复 Windows `--host-only` 下 `Ctrl+C` 无法退出的问题（`cli_shim` 命名停止事件与看门狗、`SetConsoleCtrlHandler`、`wait_host_shutdown` 与停止超时保护）。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.8.3-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3–v0.8.2` 服务端完全兼容，已升级者无需重复部署；随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.3-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：含系统键捕获增强、默认按天文件日志、`log_level` 热更新与 `--host-only` Ctrl+C 修复，内置必选 `relaydesk_ffdec.dll` 与 `LICENSE`） |
| `relaydesk-app-v0.8.3-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.8.3`：含默认按天文件日志与 `log_level` 热更新，随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.3-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.8.3`，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.8.2

发布 **RelayDesk v0.8.2**（2027-01-01）—— 全面工程瘦身与结构整理版：Windows 端彻底剥离无用的 `wgpu`/`naga`/`nsh-gpu`（`shader`）依赖并统一 `windows` 绑定至 `0.62`（Windows 依赖 crate 总数由 **438 → 374**），清理 `codec/` 重复代码与遗留命名，拆分 6 个超大单文件，升级 CI Actions 至 Node 24 并清空个人默认服务器域名。

> **升级提示**：
> 1. 通信协议保持 `v3`（与 `v0.7.3–v0.8.1` 服务端及客户端完全兼容，VPS 无需强制重部署）；
> 2. Windows 客户端仍依赖同目录必选 `relaydesk_ffdec.dll`（与 `v0.8.0`/`v0.8.1` 完全一致）；
> 3. 新安装用户的默认 `server_host` 已改为空字符串（不影响已有 `config.json` 中已保存的服务器地址）。

### 依赖瘦身与重复清理（`7c56c7a`、`123286c`、`30a3694`）

- **Windows 端移除无用 `wgpu` / `naga` / `nsh-gpu` 与 `shader` feature（`7c56c7a`）**：`v0.7.5` 起 Windows 渲染已完全切换为原生 Direct2D，本次将 `nsh-gpu` 与 `nsh-core/shader` 改为仅在非 Windows（Linux / Android）启用，并移除 `nsh-platform-windows/shader`；Windows `relaydesk-app` 依赖数由 **438 → 385**，彻底消除 `wgpu`、`naga`、`ash`、`khronos-egl`、`gpu-allocator`、`spirv`、`renderdoc-sys` 等无用链接与编译开销。
- **统一 `windows` / `windows-core` 绑定至 `0.62`（`123286c`）**：将 `relaydesk-core` 的 `windows` / `windows-core` 由 `0.61` 升级至 `0.62` 与 `nsh-platform-windows` 对齐，消除整套 `windows*` 重复 crate 编译，Windows `relaydesk-app` 依赖总数进一步降至 **374**（累计 **-64 个 crate**）。
- **清理 `codec/` 重复实现与遗留命名（`30a3694`）**：统一 `align_even`、`split_annex_b_nals` 并新增 `is_h264_idr_annex_b`（移除 `mediacodec_codec.rs`、`viewer.rs` 等处重复代码）；将 Windows 已无运行期调用的 `OpenH264Decoder` 收紧为 `#[cfg(any(not(target_os = "windows"), test))]`；将 `MfH264Encoder` 更名为 `MfVideoEncoder` 并移除 `MediaCodecH264Decoder` / `VaapiH264Encoder` / `VaapiH264Decoder` 遗留别名。

### 代码拆分与工程卫生（`92fc86b`、`21ae51e`）

- **按职责拆分 6 个超大单文件（`92fc86b`）**：保持公开 API 100% 不变，将 `codec/mod.rs`（拆出 `annex_b.rs` / `yuv.rs`）、`platform/windows.rs`（拆为 `display.rs` / `capture.rs` / `input.rs`）、`viewer.rs`（拆为 `abr.rs` / `decode_worker.rs` / `tests.rs`）、`host.rs`（拆为 `pipeline.rs` / `tests.rs`）、`dashboard.rs`（拆为 `login.rs` / `pin_modal.rs` / `tests.rs`）及 `session_view/files_drawer.rs`（拆出 `files_helpers.rs`）整理为内聚子模块。
- **CI Node 24 升级与默认域名清理（`21ae51e`）**：将 `.github/workflows/release.yml` 升级至 `actions/checkout@v7`、`actions/setup-java@v6`、`actions/upload-artifact@v7`、`actions/download-artifact@v8`、`softprops/action-gh-release@v3`；清空 `AppConfig::default().server_host` 并将占位示例域名统一改为 `relay.example.com`。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.8.2-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3–v0.8.1` 服务端完全兼容，已升级者无需重复部署；随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.2-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：彻底移除无用 `wgpu`/`naga` 与重复 `windows 0.61`，体积显著精简，内置必选 `relaydesk_ffdec.dll` 与 `LICENSE`） |
| `relaydesk-app-v0.8.2-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.8.2`：含结构拆分与配置默认项清理，随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.2-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.8.2`，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.8.1

发布 **RelayDesk v0.8.1**（2027-01-01）—— 针对多并发远程会话与首帧切换耗时发布 3 项通用可靠性修复（零显卡厂商硬编码、无协议变更）：泛化硬编 CBR 失控自愈并按丢包前编码码率检测、`SessionHello` 到达后立即预切解码器、避免并发 DXGI 同输出无效重探。

> **升级提示**：
> 1. 通信协议保持 `v3`（与 `v0.7.3–v0.8.0` 服务端及客户端完全兼容，VPS 无需强制重部署）；
> 2. Windows 客户端仍依赖同目录必选 `relaydesk_ffdec.dll`（与 `v0.8.0` 完全一致）。

### 通用可靠性与首帧优化（`1592cdb`）

- **泛化硬编 CBR 失控自愈（`host.rs`）**：将 `H265HealthMonitor` 扩展为通用 `HwEncoderHealthMonitor`，并改为统计 **TX 发送队列丢包前**的编码包数与码率（避免 3–4 Mbps 中继拥塞丢包掩盖 35–83 Mbps 的硬编失控）。连续 2 个 2s 窗口满足 `packets >= 8`、`encoded_bps >= 10 Mbps` 且 `encoded_bps > 4 × effective_bps` 时：H.265 保持现有回退 H.264 流程；H.264 仅将**当前会话**热切换至 `OpenH264Encoder` 软编（不全局禁用硬编），立即将失控码率压回目标范围并输出 Baseline Profile，避免软件解码端死锁在 `0.0 fps`。
- **首帧前提前预切解码器（`viewer.rs`）**：收到 `ControlMsg::SessionHello` 确定宿主协商编码后，立即向解码线程发送 `DecodeWorkItem::PrepareCodec(video_codec)`（保持 `ViewerEvent::Connected` 先行上报），与首帧 IDR 传输并行完成解码器切换，消除等到首包到达才重建解码器的额外延迟；同时确保退出路径在 `decode_thread.join()` 前释放全部发送端克隆与 `video_task`。
- **消除并发 DXGI 同输出无效重探（`windows.rs`）**：通过按输出索引计数的 RAII `DxgiDuplicationLease`（置于 `DuplicationState` 末尾确保先释放 COM 接口再减计数）跟踪进程内已占用的 DXGI 输出；同输出已被其他会话占用时，跳过初始重复 `DuplicateOutput`（不误触发自动 VDD）与每 3 秒的无效 D3D11 建毁重探，待占用会话退出后自动无感升回 DXGI。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.8.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3–v0.8.0` 服务端完全兼容，已升级者无需重复部署；随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.1-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：内置必选 `relaydesk_ffdec.dll`，含硬编 CBR 失控自愈与并发 DXGI 优化，随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.1-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.8.1`：含硬编 CBR 失控自愈与提前预切解码器，随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.1-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.8.1`：含 `SessionHello` 提前预切解码器优化，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.8.0

发布 **RelayDesk v0.8.0**（2027-01-01）—— Windows 10+ 控制端全面切换为独立精简 FFmpeg 解码动态库 **`relaydesk_ffdec.dll`**（原生支持 H.264 / H.265 `D3D11VA → DXVA2` 硬解与低延迟软解，清理旧 MF 解码器死代码），并按**被控编码 / 观看解码**重构设置页、新增本机编解码能力探针与确切降级去向提示。

> **升级提示**：
> 1. 通信协议保持 `v3`（与 `v0.7.3–v0.7.5` 服务端完全兼容，VPS 无需强制重部署）；
> 2. Windows 客户端新增必选解码动态库 `relaydesk_ffdec.dll`，覆盖升级时请确保与 `relaydesk-app.exe` 位于同一目录（缺失时直接报错，不回退其他解码器）；
> 3. `config.json` 编解码字段已拆分为被控端 `host_encode_mode` 与控制端 `viewer_video_codec` / `viewer_decode_mode`，旧版 `codec_preference` / `video_codec_preference` 将自动忽略并重置为默认 `Auto`（账号、设备列表、PIN、画质、外观等其余配置无损保留）。

### Windows 精简 FFmpeg 解码库（`relaydesk_ffdec.dll`）与 MF 解码死代码清理（`2c5f32d`、`0a52b13`、`425580b`）

- **独立可复现构建工具（`tools/ffdec-dll/`）**：基于 `vcpkg`（`x64-windows-static-md-release`）静态裁剪 FFmpeg（`libavcodec`、`libavutil`，**LGPL-2.1+**，未启用 GPL / version3），仅保留 H.264 / H.265 解码与 `D3D11VA` / `DXVA2` 硬件加速；产物 `relaydesk_ffdec.dll` 仅 **2.69 MB**、精确导出 6 个 `ffdec_*` C ABI 接口、零非系统外部 DLL 依赖。
- **动态加载与 fail-fast 策略（`ffmpeg_codec.rs`）**：Windows 端通过 `LoadLibraryExW` 动态加载 `relaydesk_ffdec.dll`（优先 exe 同目录，回退环境变量 `RELAYDESK_FFDEC_DLL`），支持 `D3D11VA → DXVA2 → 低延迟 slice 多线程软解` 自动降级；无 DLL 时直接报错，不再隐式回退 MF 或 OpenH264。
- **清理旧 Windows MF/DXVA 解码器死代码**：从 `mf_codec.rs` 中移除约 875 行旧解码器与 `CodecBackend::MediaFoundationSoftware` 逻辑，Media Foundation 仅保留用于 Windows 硬件编码。
- **发行流水线集成**：Windows Release 任务从仓库固定 `ffdec-v1` Release 下载 `relaydesk_ffdec.dll` 并严格校验 SHA-256 后运行测试与打包。

### 按角色重构设置页、本机能力探针与明确降级去向展示（`5104214`、`c57fbce`、`621bfe8`）

- **设置页按角色拆分，消除无效组合**：
  - 桌面被控端「本机与访问安全 → 画面编码（共享本机）」收敛为 3 档：`自动 (含 H.265)` / `仅 H.264` / `仅软编`；
  - 跨平台控制端「远程观看与外观」拆分为独立的「解码格式」（`优先 H.265` / `仅 H.264`）与「解码方式」（`自动` / `仅硬解` / `仅软解`）；Android 纯控制端自动隐藏被控编码设置。
- **本机编解码能力探针与显式降级提示**：新增 `probe_local_capabilities()`（覆盖 Windows MF + FFmpeg、Linux VA-API 与 Android `MediaCodec`），在设置页实时提示当前环境缺失硬编/硬解、H.265 不可靠或缺失 `relaydesk_ffdec.dll` 时的确切降级去向（如 `H.264 硬编 (HW: MediaFoundation)`、`SW: FFmpeg`、`H.264 / SW: OpenH264`）。
- **连接详情与文档/合规补齐**：
  - 「连接详情」卡片与复制报告同步展示编码/解码回退目标与原因（包括 FFmpeg 内部 HW→SW 动态降级）；
  - 将 `CodecError::H264` 展示文案中性化为 `video codec error: {0}`；
  - 同步更新 `README.md`（H.265/H.264、`relaydesk_ffdec.dll`、Direct2D、协议 v3、LGPL-2.1+ 构建说明），并在 Windows / Linux 发行包中随包附带 `LICENSE`。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.8.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3–v0.7.5` 服务端完全兼容，已升级者无需重复部署；随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.0-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：内置必选 `relaydesk_ffdec.dll` 支持 H.264/H.265 `D3D11VA`/`DXVA2` 硬解与低延迟软解，含新版设置页与 `LICENSE`） |
| `relaydesk-app-v0.8.0-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.8.0`：按角色重构设置页与本机能力降级提示，随包附带 `LICENSE`） |
| `relaydesk-app-v0.8.0-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.8.0`：按角色重构设置页与本机能力降级提示，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.5

发布 **RelayDesk v0.7.5**（2026-12-31）—— 彻底修复 Windows 非 D3D12 显卡（如 Glenfly Arise1020、老旧核显、虚拟机/RDP）作为控制端连接时画面黑屏的问题，消除首会话 `wgpu` 渲染器 ~0.7–1.0 秒冷启动卡顿，并修复 Windows 硬件解码低延迟属性与纯软件模式解码 H.264 High Profile 兼容性。

### Windows 控制端原生 Direct2D 内联视频渲染（`88846b3`）

- **替换 Windows 端 `gpu_view` (`wgpu`) 为原生 Direct2D `NativeComponent` (`relaydesk.video`)**：
  - 在非 D3D12 显卡（如 Glenfly Arise1020）上，`wgpu` 会回退到隐藏 WGL OpenGL 4.5 + PBO `glReadPixels` 回读路径，导致解码正常（`12–19 fps`、0 报错）却输出全黑画面，且首次会话冷启动卡顿 **735–1075 ms**；
  - 新方案直接在 NSH 主窗口已有的 Direct2D / D3D11 `ID2D1DeviceContext` 上复用 `ID2D1Bitmap1`（`DXGI_FORMAT_B8G8R8A8_UNORM` 原生零格式转换），按需合并防抖重绘，并自动处理 GPU 设备丢失重建与 Per-Monitor DPI 视口对齐；
  - 内联参与 Direct2D 绘制（无子 HWND 层级遮挡问题），全 Windows 显卡通用（零厂商硬编码），在 D3D12 显卡上亦省去一层跨设备共享纹理与显存占用；Android 与 Linux 保持现有 `wgpu` `gpu_view()` 不变。

### Windows MF 解码器低延迟修复与纯软件 High Profile 兼容（`9929880`）

- **修复 `CMSH264DecoderMFT` 低延迟属性类型错误**：`CODECAPI_AVLowLatencyMode` 改为优先传 `VT_UI4(1)`（失败再回退 `VT_BOOL`），消除 `0x80070057 (VT_UI4 != pValue->vt)` 报错，确保 Windows DXVA/CPU 解码低延迟模式真正生效。
- **Windows 纯软件解码支持 H.264 High Profile**：新增 `SW: MediaFoundation`（不绑定 `SET_D3D_MANAGER` 的系统内置 `CMSH264DecoderMFT` 纯 CPU 解码模式），在 `Software (CPU)` 偏好及硬件解码运行期兜底回退时优先启用（仍保留 `SW: OpenH264` 二级兜底），彻底解决此前 `OpenH264` 解码 Windows 硬件编码器 High Profile 码流报 `Native:16384` / `0.0 fps` 的问题。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.5-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3` / `v0.7.4` 服务端完全兼容，已升级者无需重复部署） |
| `relaydesk-app-v0.7.5-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：原生 Direct2D 视频渲染彻底解决非 D3D12 显卡控制端黑屏与首会话冷启动延迟，并支持 `SW: MediaFoundation` 软解 High Profile） |
| `relaydesk-app-v0.7.5-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.7.5`） |
| `relaydesk-app-v0.7.5-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.7.5`，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.4

发布 **RelayDesk v0.7.4**（2026-12-30）—— 以 **100% 普适、零显卡厂商硬编码** 的行为检测与自愈机制解决硬件 H.265 编码器 `ForceKeyFrame` 失效与全屏滚动 CBR 码控失守问题，同时加速重连首帧、消除静止桌面编码空转与首次滚动 VBV 瞬时过冲。

### 待命探针实测 `ForceKeyFrame` 与移除 `GOP=1` 绕过（`6cdde12`）

- **零厂商硬编码的待命行为验证**：Windows Host 启动后在后台预热硬件 H.265 时，紧跟 Frame #0（自然 IDR + 参数集提取）加送 1 帧灰帧并调用标准 `CODECAPI_AVEncVideoForceKeyFrame = 1`；若该硬件编码器静默忽略 `ForceKeyFrame` 输出非 IDR 帧，则立即在进程内标记硬件 H.265 不可靠（`HW_H265_ENCODER_UNRELIABLE`）并**后台直接改预热硬件 H.264**，无需任何 GPU 厂商名称硬编码，且首次建连即可复用已预热的 H.264 实例保持低首帧延迟。
- **移除危险的 `GOPSize = 1 → 1800` 绕过**：删除 `MfKeyFrameController` 及其按厂商名切换 `GOP=1` 的逻辑（实测实验 6 证实部分硬件 H.265 编码器运行期切 `GOP=1` 会将 CBR 码控直接打崩 5.1× 至 `169 Mbps`），回归标准低延迟 `ForceKeyFrame` 控制。

### H.265 运行期健康监控自愈与待命编码器记忆（`14e474a`）

- **跨平台 H.265 运行期健康自愈（`H265HealthMonitor`）**：在 `Auto` 模式下对所有硬件 H.265 编码器（Windows Media Foundation / Linux VA-API）持续监测两类硬故障：
  1. 连续 2 个 2 秒动态窗口实际输出码率同时超过 `4× effective_bps` 且 `>= 10 Mbps`（持续 CBR 失控）；
  2. 运行期显式请求关键帧后连续 3 个输出包均非 IDR（兼容 1–2 帧异步流水线延迟的 `ForceKeyFrame` 静默失效）。
  触发后无缝热切当前会话至 H.264（控制端自动随新码流切换解码器并更新连接信息），并在本进程内记住降级结果避免重连反复踩坑。
- **待命预热跟随最近协商编码器**：新增 `resolve_standby_prewarm_codec` 记忆本机最近实际协商使用的编码器；当控制端配置 `H.264 Only` 时，会话结束后后台直接预热 H.264，消除重连 ~440 ms 冷启动耗时。

### 静止清晰度补帧收敛早停（`8e1c4e3`）

- **`StaticRefinementTracker` 连续 `< 2 KB` 早停**：在异步流水线排空（Phase 1）完成后、静止清晰度补帧（Phase 2）期间，一旦连续 2 帧输出体积 `< 2 KB`（表明静态文字已完全收敛清晰），立即停止后续冗余补帧（不再空转跑满 40 帧），既降低静止期 GPU/CPU 占用，又避免向 CBR VBV 漏桶灌满空帧预算引发刚一滚动时的瞬时码率毛刺。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.4-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.3` 服务端完全兼容，已升级至 `v0.7.3` 者无需重复部署） |
| `relaydesk-app-v0.7.4-windows-x86_64.zip` | Windows 10/11 客户端（推荐升级：新增待命 `ForceKeyFrame` 行为验证、运行期 H.265 CBR 失控自愈、待命编码器记忆与静止补帧收敛早停） |
| `relaydesk-app-v0.7.4-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.7.4`，含 H.265 运行期健康自愈与静止补帧收敛早停） |
| `relaydesk-app-v0.7.4-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.7.4`，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.3

发布 **RelayDesk v0.7.3**（2026-12-30）—— 彻底根治 H.265 中继会话在快速滚动页面时出现 `34+ Mbps` 码率失控以及 `0.0 fps / 0 kbps` 长时间卡死黑洞的问题，同时保留原生硬件 H.265 低延迟编解码与双通道操控流畅度。

### Windows MF H.265 严控 CBR 码率与宿主机过冲保护（`a14c0e8`）

- **移除 Windows MF H.265 的 `CODECAPI_AVEncVideoMinQP` 覆盖**：新增 `mf_encoder_min_qp(codec)`（仅 H.264 保留 `STEADY_MIN_QP = 22`，H.265 不再写入 `MinQP`）。经实机验证，`Glenfly MFT H.265` 在设置 `MinQP` 时会劫持 CBR 为近似固定 QP 模式并在快速滚动期飙升至 `25–34.4 Mbps`（目标码率的 11.5×）；移除后严格服从 `MeanBitRate` CBR 码控（`1.4–3.0 Mbps`，~40 dB PSNR）。
- **宿主机实际码率过冲保护**：在 `SendBackpressureThrottle` 中新增不触发冗余 IDR 的 `on_congestion` 信号；若 2 秒窗口内持续动态画面（`>= 8 帧`）的实际输出码率超过当前目标码率的 `2.5×`，自动下调编码器目标码率兜底。

### 移除中继服务器静默丢帧黑洞（`f805962`）

- **视频中继改为直转透传 TCP 背压**：删除 `crates/relaydesk-server/src/ws_session.rs` 中 `VideoRelayQueue` 的 `dropping_until_idr` 静默丢 P 帧逻辑（净精简 178 行），与控制通道统一使用直转透传 `bridge_passthrough`（对齐 RustDesk `hbbr` 透明转发原理）。
- 单会话服务端内存缓冲收窄至单帧级别，且下行拥塞时 TCP 背压直接回传至被控端触发降码率与即时恢复，彻底消除 `GOP = 1800`（60 秒）期间被控端 `tx_drops = 0`、控制端 `0 kbps` 的假通死锁（推荐同步升级 VPS 上的 `relaydesk-server`）。

### 视频通道拥塞感知与客户端输入停顿自愈（`a9193fb`）

- **宿主机视频通道写阻塞感知**：`video_send_task` 测量单帧 `video_sender.send(&wf).await` 耗时，超过 `150 ms` 即通过 `CaptureControl::record_video_send_ms` 上报捕获循环触发 `SendBackpressureThrottle` 降码率，并在 `--log-level debug` 遥测中新增 `max_tx_ms` 观测字段，解决双通道架构下 `Ctrl` 通道低 RTT 掩盖 `Video` 通道拥塞的问题。
- **控制端 ABR 活跃视频门控**：`AbrController::on_sample_with_activity` 仅在窗口内真实收到视频帧（`video_active == true`）时允许上调码率，避免静态空闲或视频断流期间盲目拉高目标码率。
- **控制端输入后停顿自愈看门狗**：新增 `VideoStallWatchdog`（含单元测试），在非暂停状态下若用户发起滚动/点击/按键等活跃输入后超过 `1.2 s` 未收到任何新视频帧，自动下发带 `3 s` 冷却的 `RequestKeyframe`，即使连接旧版中继服务器也能快速自愈。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.3-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（**强烈推荐同步升级**：移除视频中继 `dropping_until_idr` 60 秒黑洞，直转透传 TCP 背压并支持 `viewer_codecs` 协商） |
| `relaydesk-app-v0.7.3-windows-x86_64.zip` | Windows 10/11 客户端（修复 MF H.265 `MinQP` 破坏 CBR 码控问题，新增码率过冲保护与视频通道发送阻塞感知） |
| `relaydesk-app-v0.7.3-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.7.3`，含视频通道拥塞感知、ABR 活跃视频门控与输入停顿自愈） |
| `relaydesk-app-v0.7.3-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（新增 ABR 活跃视频门控与输入后停顿 1.2 s 自动请求恢复关键帧，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.2

发布 **RelayDesk v0.7.2**（2026-12-30）—— 根治硬件 H.265 编码器（如 `Glenfly MFT H.265`）在 0 B 帧模式下虚报 `max_num_reorder_pics = 4` 导致 Android `MediaCodec(video/hevc)` 攒帧触发 800 ms 自动回退的问题，并加固 Android 线性 YUV 颜色格式协商与回退诊断透出。

### HEVC 零重排比特重写、Android MediaCodec 加固与回退可观测性（`00c648d`）

- **HEVC VPS/SPS 零重排比特级修正**：
  - 新增纯 Rust 比特级重写器 `patch_hevc_nal_zero_reorder` / `patch_hevc_annex_b_zero_reorder`（附基于真实 Glenfly 77B 参数集的完整比特级往返单元测试）：将 VPS/SPS 中的 `max_num_reorder_pics` 与 `max_latency_increase_plus1` 改写为 `0`，同时保留 `max_dec_pic_buffering_minus1` 及后续全部语法元素不变（原值已为 `0` 时零分配原样放行）。
  - 在 Windows MF `AnnexBParamSetInjector` 与 Android `MediaCodecVideoDecoder` 双侧自动生效，彻底消除 4 帧（~200 ms）DPB 重排序缓冲，让 Android / Windows / Linux 解码端收到首帧 H.265 IDR 即刻出图。
- **Android `MediaCodec` 线性 YUV 颜色格式级联协商**：
  - `AMediaCodec_configure` 按 `NV12 (21) + low-latency` → `I420 (19) + low-latency` → 默认极简配置顺序级联（失败自动重建句柄再试），防止高通/联发科 `c2.*.hevc.decoder` 在 ByteBuffer 模式下默认输出 UBWC 等私有压缩格式。
- **首帧静默窗口放宽与回退原因透出**：
  - 将 `VideoDecodeWorker` 首帧静默回退窗口从 `3 包 / 300 ms`（上限 6 包）调整为 `5 包 / 600 ms`（上限 10 包），减少对多级流水硬件解码器的误判。
  - 新增 `ViewerEvent::CodecFallback`，仅在真正发生 H.265 → H.264 回退时于「复制连接详情」中附带一行 `编码回退 / Codec Fallback` 原因（正常 H.265 运行时不显示，零界面干扰）。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.2-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.x` 协议完全兼容） |
| `relaydesk-app-v0.7.2-windows-x86_64.zip` | Windows 10/11 客户端（新增 HEVC VPS/SPS 零重排比特重写，消除 H.265 解码端 4 帧 DPB 重排延迟） |
| `relaydesk-app-v0.7.2-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.7.2`，含回退原因复制与首帧静默窗口优化） |
| `relaydesk-app-v0.7.2-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（新增线性 NV12/I420 级联协商、防御性零重排重写、首帧静默窗口优化与回退原因复制，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.1

发布 **RelayDesk v0.7.1**（2026-12-30）—— 基于 Windows 10 + `Glenfly Arise1020` 原生 Media Foundation 实机实验数据，彻底修复 **Windows MF H.265 (HEVC) 硬件编码**在 CPU NV12 输入路径下的 6 字节空包、关键帧误判、参数集缺失、`ForceKeyFrame` 失效与 `MinQP` 锁定问题，让 Android `MediaCodec(video/hevc)` 与 Windows MF H.265 硬编端到端 0 错跑通。

### Windows Media Foundation H.265 硬编全面修复（`c8478cf`）

- **修复 CPU 内存输入路径与 D3D Manager 冲突**：移除 MF 编码器侧多余的 `MFT_MESSAGE_SET_D3D_MANAGER` 绑定与 D3D11 设备缓存（仅解码端 DXVA 保留），对齐 FFmpeg `mfenc.c` 的纯 CPU `MFCreateMemoryBuffer` 模式；补齐 NV12 输入媒体类型 `MF_MT_DEFAULT_STRIDE` / `MF_MT_SAMPLE_SIZE`，并保留必需的 `MF_MT_MPEG2_PROFILE = Main`，彻底消除 `Glenfly MFT H.265` 空壳 6 字节 `TRAIL_R(1)` 输出。
- **动态放大可复用输出缓冲（`provides_samples=0`）**：将调用方预分配输出缓冲从 `512 KB` 提升至按分辨率缩放（1080p ~`4 MB`、4K ~`16 MB`）并支持单个 `IMFSample` 跨帧复用（调用 `DeleteAllItems()` 清除旧属性避免伪关键帧）与 `MF_E_BUFFERTOOSMALL` 自动翻倍重试，避免高纹理复杂 H.265 IDR 溢出。
- **Annex-B NAL 级关键帧判定与空壳过滤**：新增纯 Rust `inspect_annex_b` / `AnnexBParamSetInjector` 并附完整单元测试，结合 `MFSampleExtension_CleanPoint` 与真实非空 Annex-B VCL 切片（H.265 `IDR/CRA 19..=21` / H.264 `IDR 5`）判定关键帧，解决 `Glenfly MFT H.265` 恒定写入 `CleanPoint=0` 及过滤 6 字节空 NAL 头的问题。
- **缓存并自动前置 `VPS+SPS+PPS`（与 H.264 `SPS+PPS`）**：在 Frame #0（含后台 standby 热身黑帧）提取并缓存 77 字节 `VPS(32)+SPS(33)+PPS(34)`，后续任意不含内联参数集的关键帧自动前置补齐，确保 Android `MediaCodec(video/hevc)` 首帧接入、切屏与重连 0 错解码。
- **`ForceKeyFrame` 失效自愈（`GOPSize=1 → IDR → 恢复`）**：新增 `MfKeyFrameController`，对 `Glenfly MFT H.265` 默认启用（且对任意其他 `ForceKeyFrame=1` 静默失效的驱动自动切换），保障复用待命热身实例后的真实首帧与运行期按需关键帧 100% 立即产出 `IDR_N_LP(20)`。
- **统一稳态 `MinQP = 22`**：移除启动期 `MinQP = 34 → 22` 动态切换，避免忽略运行期 `MinQP` 修改的显卡驱动整场会话锁死在模糊画质，改由运行期验证生效的 `1.5 Mbps` 起始 CBR 码控平衡首帧体积与稳态文字清晰度。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（与 `v0.7.0` 协议完全兼容） |
| `relaydesk-app-v0.7.1-windows-x86_64.zip` | Windows 10/11 客户端（完整修复 MF H.265 硬编 CPU 模式、`VPS+SPS+PPS` 自动补发、`GOP=1` 强制 IDR、`CleanPoint` NAL 判定与大缓冲复用） |
| `relaydesk-app-v0.7.1-linux-x86_64.tar.gz` | Linux 客户端（同步升级至 `v0.7.1`） |
| `relaydesk-app-v0.7.1-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（同步升级至 `v0.7.1`，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.7.0

发布 **RelayDesk v0.7.0**（2026-12-30）—— 零新增依赖全链路落地 **H.265 (HEVC) 硬件编解码自动协商**（Windows Media Foundation / Android MediaCodec / Linux VA-API），配合 **`DisplayRemoting` 场景优化、首帧动态 MinQP 控峰、延后分辨率枚举**，并在「连接详情」展示实时编码标准、在「应用设置」提供全局视频编码偏好设置。

> **升级提示**：本版本将控制通道协议升级至 `PROTOCOL_VERSION = 3`（用于握手协商 H.265 / H.264 及运行期无缝回退），请将**控制端与被控端同步升级至 `v0.7.0`**；中继服务端推荐同步升级（旧版中继服务端亦可兼容运行，由 `SessionHello` 完成自动协商）。

### 全链路 H.265 (HEVC) 零额外依赖自动协商

- **协议层与服务端零额外 RTT 能力协商（`7f5a8dd`）**：
  - 复用 `VideoFrame` 现有 `flags` 第 2 位（`VIDEO_FLAG_HEVC = 0x02`）标识 H.265 / H.264，零额外包头开销，保持服务端零拷贝 IDR 感知丢帧逻辑不变。
  - `CreateSessionRequest` / `SessionInvite`（向后兼容 JSON）及 `SessionHello` 携带控制端支持的视频编码列表；新增 `ControlMsg::SwitchVideoCodec` 支持运行期解码异常时通知被控端毫秒级无缝切换回 H.264。
- **跨平台 H.265 硬编/硬解抽象与 Linux / Android 适配（`030e052`、`de06f78`）**：
  - 新增 `VideoCodecPreference`（`Auto` 优先 H.265 / `H264Only` 兼容模式）及跨平台能力探测与纯协商逻辑。
  - **Android**：`MediaCodecVideoDecoder` 原生扩展支持 `video/hevc` 硬解，提取 HEVC Annex-B `VPS(32)/SPS(33)/PPS(34)` 拼装 `csd-0`、识别 `IDR/CRA(19..=21)` 并直接使用帧头分辨率配置，零额外依赖。
  - **Linux**：基于现有 `kodecs-vaapi` 扩展支持 VA-API `Codec::H265` 硬件编码与硬件解码（覆盖 AMD Mesa / Intel iHD）。
- **Windows Media Foundation H.265 硬编、`DisplayRemoting` 与首帧动态 MinQP（`97a7229`）**：
  - 泛化 MF 硬件编码器同时支持 `MFVideoFormat_HEVC` 与 `MFVideoFormat_H264`（显式要求 `MFT_ENUM_FLAG_HARDWARE` 且不做 DXGI Adapter VendorId 过滤，完整兼容 Glenfly Arise1020、AMD AMF、Intel QSV、NVIDIA NVENC，**无需安装微软商店 HEVC 扩展**）。
  - Windows 控制端自动探测 `CLSID_MSH265DecoderMFT`：已装扩展走 DXVA H.265 硬解，未装扩展（如 Win10 政府版/企业版）自动声明仅支持 H.264 无感回退。
  - 新增 `CODECAPI_AVScenarioInfo = eAVScenarioInfo_DisplayRemoting` 远控场景提示；待命热身池按协商首选编码器自动预激活热身（如 Glenfly 65fps H.265 MFT）；首帧 IDR 临时使用 `MinQP = 34` 控峰，首帧发出后立刻恢复 `MinQP = 22` 配合静态锐化收敛文字清晰度。
- **双端零 RTT 协商与延后分辨率枚举（`cb678f4`）**：
  - 将 `build_display_list()` 的 Win32 分辨率枚举（`EnumDisplaySettingsW`）从首帧抓屏前移至首帧 IDR 发出后立即补发，首帧建连链路直接再省 `~25–33 ms`。
  - Host `PrewarmedSession` 与 Viewer `PrewarmedDecoder` 并行按协商编码器预热；当 Android/Linux 硬件 H.265 解码出现连续错误或超时时自动发送 `SwitchVideoCodec(H264)` 无缝回退 H.264。

### UI 与工程构建

- **连接详情与全局视频编码设置（`8cf43df`）**：
  - 「连接详情」面板与「复制连接详情」调试报告新增 **`视频编码 / Video Codec`** 字段，实时显示当前协商/运行中的 `H.265` 或 `H.264`。
  - 「应用设置 → 画质与外观」新增全局 **`视频编码格式`** 切换项（`优先 H.265` / `仅 H.264`），持久化至 `config.json`，桌面端切换后自动重载并按新偏好重新预热被控端硬编缓存。
- **精简 GitHub Actions 工作流（`f290c08`）**：
  - 移除每次 `push` 触发的独立 `ci.yml`，合并测试门禁与三端构建到仅在推送 `v*` tag 时触发的单一 `release.yml`（4 个并行/发布任务，消除重复编译）。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.7.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（支持在 `SessionInvite` 中零 RTT 透传控制端 H.265/H.264 编解码能力） |
| `relaydesk-app-v0.7.0-windows-x86_64.zip` | Windows 10/11 客户端（MF 原生 H.265/H.264 硬编免 HEVC 扩展、`DisplayRemoting`、首帧动态 MinQP、延后分辨率枚举、连接详情编码显示与全局设置） |
| `relaydesk-app-v0.7.0-linux-x86_64.tar.gz` | Linux 客户端（VA-API H.265/H.264 硬编硬解自动协商、连接详情编码显示与全局设置） |
| `relaydesk-app-v0.7.0-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）控制端（`MediaCodec` H.265/H.264 硬解自动协商与失败回退、连接详情编码显示与全局设置，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.26

发布 **RelayDesk v0.6.26**（2026-12-29）—— 针对实机 Android 控制 Windows 10（`Glenfly MFT H.264 Video Encoder` 等硬编显卡）经 WSS 中继在复杂画面下暴露的 **`1.0 fps / 3.4 Mbps` 关键帧风暴**以及 **首帧 ~504 ms 硬件编码器冷启动 + ~150 ms DXGI 建设备耗时**，分 3 项完成端到端根治与首帧再提速。

### 关键帧风暴根治、首帧超时与 MinQP 约束

- **扩大 Viewer 解码缓冲与双端关键帧冷却，消除 `1.0 fps` 关键帧风暴（`1bdfba1`）**：
  - 将 Viewer 侧视频解码接收队列 `raw_nal_tx` 容量从 `4` 扩大至 **`32`**，并给队列溢出触发的 `RequestKeyframe` 增加 **`2s` 冷却防抖**，彻底避免单个大体积 IDR 后紧跟的十余个小 P 帧在单次 TCP burst 中集中到达时击穿缓冲、向 Host 疯狂索要 IDR。
  - 在 Host 侧 `CaptureControl` 增加对远端 `ControlMsg::RequestKeyframe` 的 **`1.5s` 冷却节流**（本地切屏、分辨率切换与解除暂停不受限），形成双端护栏，根治所有画质档位（自动 / 流畅 / 均衡 / 高清）下的关键帧死循环。
  - 将 Windows Media Foundation 异步硬编**首帧**事件等待超时从 `500 ms` 放宽至 **`1500 ms`**（稳态帧保持 `500 ms`），消除冷启动临界 ~501 ms 超时补帧；并设置 `CODECAPI_AVEncVideoMinQP = 22`，避免复杂桌面 IDR 在无谓的极低 QP 上浪费码率。

### Windows DXGI 抓屏独立设备缓存与 MF 硬编后台热身

- **为 DXGI 抓屏维护独立 D3D11 设备缓存（`65b62a4`）**：
  - 为 `WindowsDxgiCapturer` 维护完全独立于 Media Foundation `IMFDXGIDeviceManager` 的专用 D3D11 设备缓存（启用 `SetMultithreadProtected(true)` 与 TDR/桌面切换自动重建），在保持与异步硬编零争抢（稳态 `18–20 fps`）的同时，消除每次建连/重连的 `~120–150 ms` DXGI 建设备耗时；Host 停止时自动清理释放。
- **后台预激活热身待命 MF 硬编实例，消除首帧 ~500 ms VPU 冷启动（`1ce83e6`）**：
  - 在 Host 空闲预热及会话断开后的后台补池阶段，按主屏真实物理分辨率（`enable_per_monitor_dpi_awareness()` + `GetSystemMetrics`）预先激活 1 个待命 `ActiveMfEncoder` 并喂入 1 帧纯黑 NV12 热身帧，把显卡驱动的一次性 VPU 冷启动（如 Glenfly ~504 ms）完全消化在后台；仅在 0 帧缓冲即时出包时缓存，杜绝黑帧泄漏。
  - 新会话接入匹配分辨率时直接复用已热身实例（单调递增调整 PTS 基准并同步码率），将首帧硬件编码耗时从 `~504 ms` 压至 `~20 ms` 级；分辨率不匹配或 Host 退出时自动释放，零 GPU 句柄泄漏。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.26-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖） |
| `relaydesk-app-v0.6.26-windows-x86_64.zip` | Windows 10/11 客户端（根治 1fps 关键帧风暴、独立 DXGI D3D11 缓存、后台预热身 MF 硬编实例消除首帧 ~500ms 冷启动、`MinQP=22` 与首帧 1500ms 超时） |
| `relaydesk-app-v0.6.26-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / Wayland PipeWire / X11，含 32 帧解码缓冲与双端关键帧冷却护栏） |
| `relaydesk-app-v0.6.26-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（32 帧解码队列 + 2s 溢出 IDR 冷却彻底根治复杂画面 1fps 卡死，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.25

发布 **RelayDesk v0.6.25**（2026-12-29）—— 针对 Android 实机经 WSS 中继连接 Windows 10 暴露的**首帧 437 KB 巨包 / 616 ms 编码卡顿**与**稳态码率超标 / 6 fps 帧率退化**问题，落地 4 项底层性能优化与细粒度调试打点。

### Windows 抓屏/硬编控峰与帧率恢复

- **解除 DXGI 抓屏与 MF 异步硬编的 D3D11 设备共享争抢（`315045e`）**：
  - 保留 Media Foundation 编码器独立的 D3D11 设备与待命 `IMFActivate` 探针缓存（维持 1 ms 级探测与重连提速），同时让 `WindowsDxgiCapturer` 使用独立 D3D11 设备（同屏切换仍复用自身设备），彻底消除抓屏线程 `CopyResource + Map(READ)` 与 MF 异步编码线程 `IMFDXGIDeviceManager::LockDevice` 的全局锁及 GPU 管线同步争抢。
- **MF H.264 编码器切换为严格 CBR 控峰、低延迟档位与紧 PTS 限幅（`315045e`）**：
  - 参考 RustDesk 优先启用 **`CBR`** 码控（退化回落 `PeakConstrainedVBR`）并收紧 VBV 缓冲至 `bitrate / 32`（`32–128 KB`），解决「流畅（1.5 Mbps）」模式下实际输出超标至 `2.7 Mbps` 及 `437 KB` 巨型 IDR 顶爆中继队列引发 bufferbloat 的问题。
  - 将 `CODECAPI_AVEncCommonQualityVsSpeed` 从 `70` 调整至低延迟均衡档 `33`，并将 `WallClockPtsTracker::MAX_DELTA_HNS` 从 `250 ms` 收紧至 `66.7 ms`，防止低帧率/静止恢复帧将单帧码率预算放大 7.5 倍。
  - 读取并输出硬件 MFT 名称（`MFT_FRIENDLY_NAME_Attribute`），并在异步事件等待超时时输出 `debug` 日志便于定位显卡驱动行为。

### 首帧轻量化、被控端背压自适应降码与细粒度调试日志

- **首帧轻量化、发送背压自适应降码与 WSS `AutoAbr` 上限收紧（`0dbc6f0`）**：
  - 预热期与首帧 IDR 编码统一以 `≤ 1.5 Mbps` 起步（首帧 IDR 体积压进 ~60–120 KB，大幅减少新建 WSS 连接 TCP 慢启动轮次），首帧发出后立刻同步至目标码率。
  - 新增被控端 `SendBackpressureThrottle`：当 `video_tx` 遭遇网络背压丢帧时立即本地按 `0.7×` 衰减生效码率（带静默冷却期缓慢回升），并对背压触发的恢复 IDR 做 `500 ms` 防抖节流，彻底打破“队列满 → 狂打巨型 IDR → 再次堵死”的正反馈循环。
  - `QualityPreset::AutoAbr` 区分传输通道：WSS 中继以 `2.0 Mbps` 起步、自动上限 `4.0 Mbps`（避免仅凭控制通道 `20 ms` RTT 盲目推高至 `8 Mbps`）；LAN 直连与手动 `High`（8M）/ `Balanced`（4M）/ `Smooth`（1.5M）档位保持不变。
  - 在 `--log-level debug` 下新增首帧 `capture_ms` / `encode_ms` / `repeat_passes` / `startup_bps` 打点及运行期每 2 秒一条的视频管线遥测（`fps` / `kbps` / `avg_cap_ms` / `avg_enc_ms` / `avg_kb` / `max_kb` / `tx_drops` / `effective_bps`）。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.25-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖） |
| `relaydesk-app-v0.6.25-windows-x86_64.zip` | Windows 10/11 客户端（解耦 DXGI/MF D3D11 设备、严格 CBR 控峰与 `QualityVsSpeed=33`、首帧 ≤1.5M 轻量化、被控端背压降码与 2s 管线调试打点） |
| `relaydesk-app-v0.6.25-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / Wayland PipeWire / X11，含首帧轻量化、被控端背压自适应降码与 WSS `AutoAbr` 优化） |
| `relaydesk-app-v0.6.25-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 WSS `AutoAbr` 2M→4M 合理上限优化，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.24

发布 **RelayDesk v0.6.24**（2026-12-29）—— 修复 **Windows 重定向父进程下远程 ConPTY 终端 stdio 泄漏与退出尾包截断问题**，清零 Windows 全量 Clippy 告警并打通三端（Windows / Linux / Android）全绿 CI，同时同步更新 `README.md` 与最新架构、参数和工作流保持一致。

### Windows ConPTY 终端与稳定性修复

- **修复重定向父进程下 ConPTY stdio 泄漏与退出尾包刷新竞态（`8f32d5e`）**：
  - 在 Windows 原生 ConPTY 启动路径中检测父进程 stdio 是否被重定向至管道或文件（如 `> host.log`、服务托管或 CI 测试运行器）：仅在重定向场景下设置 `STARTF_USESTDHANDLES` 防止子 shell 绕过 ConPTY 泄漏至父进程管道，同时在普通 GUI 与交互式控制台场景保持 Win10 收发行为不变。
  - 在 `relaydesk-pty-wait` 退出监听线程增加最多 `150 ms` 的 `Condvar` 尾包刷新等待（收到输出管道 EOF 或主动 `shutdown()` 时立即唤醒），避免子进程快速退出时 `ClosePseudoConsole` 提前截断 ConPTY 异步渲染线程的最后几行输出。
  - 同步加固 Windows PTY 单元/E2E 测试（先确认回显标记再发送 `exit`）并将 TCP 隧道关闭端口连接失败测试超时由 `2s` 调整至 `6s` 以适配 Windows 回环端口 ~2s 的 TCP SYN 重传周期。
- **清零 Windows 平台 Clippy 告警与堆栈优化（`99a7df2`、`6dfc25a`）**：
  - 将 `ActiveHost::InProcess(Box<InProcessHostRuntime>)` 装箱消除 Windows 下的 `large_enum_variant` 告警。
  - 清理 `mf_codec`、`fs_ops`、`platform/windows`、`windows_vdd`、`terminal`、`key_grab` 中的 Windows 平台 Clippy 告警（未使用导入、可合并 `if`、`as_chunks`、`unnecessary_unwrap` 等）。

### 文档更新

- **同步更新 `README.md`（`0f6b94f`）**：
  - 补全最新首帧加速链路说明（服务端公网源 IP 比对 + 客户端本地子网零等待竞速、跨会话 D3D11/MFT 预热缓存、预抓预编首帧 IDR、并行解码器预热、统一画质模式设置）、远端文件竖三点菜单与连接详情一键复制功能，以及服务端 `--trust-proxy` / `--log-level` / `-V` 和客户端常用 CLI 参数与 CI 校验命令。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.24-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖、公网源 IP 比对与 `--log-level`/`--trust-proxy`/`-V`） |
| `relaydesk-app-v0.6.24-windows-x86_64.zip` | Windows 10/11 客户端（修复重定向父进程下 ConPTY stdio 泄漏与退出尾包截断、含 `relaydesk-app.com` 控制台包装器与最新首帧加速优化） |
| `relaydesk-app-v0.6.24-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / Wayland PipeWire / X11，含最新首帧加速、统一画质设置与 `--log-level`） |
| `relaydesk-app-v0.6.24-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.23

发布 **RelayDesk v0.6.23**（2026-12-29）—— 再次深度压缩中继**首帧出图延迟**（被控端握手窗口期预抓预编首帧 IDR、控制端并行预创建解码器、服务端公网 IP 比对 + 客户端本地子网零等待直连中继），上线 **Windows `relaydesk-app.com` 控制台包装器与 `--log-level` 日志级别参数**彻底解决终端抢行与 `Ctrl+C` 残留占用端口问题，并将**画质模式统一收口至「设置 → 画质与外观」**。

### 中继首帧再加速（端到端零协议变更）

- **被控端预热期提前抓帧并预编首帧 IDR（`2bc4d19`）**：
  - `PrewarmedSession` 完成硬件编码器预热后，趁 WSS/LAN 握手空窗期直接预抓首帧并编出首个 H.264 IDR（异步硬件 MFT 自动补喂至吐包），`attach()` 时 0 ms 立即发出，并自动去重握手管道中紧随 `SessionHello` 的首条冗余 `RequestKeyframe`。
  - 未发出首包前将主循环间隔由 `33 ms` 降至 `2 ms`，同时将 Windows 静止桌面一次性 GDI 快照阈值 `DXGI_STATIC_SEED_GRACE` 由 `45 ms` 降至 `16 ms`（单次 20 ms 超时立即出首帧），累计削减约 70~110 ms 串行等待。
- **控制端并行预创建解码器并消除视频收流阻塞（`1b4cfc9`）**：
  - 新增 `PrewarmedDecoder`，点击连接发起网络握手的同时即在专用解码线程并行执行 `create_decoder()`（将 Android 跨 Binder 创建 `AMediaCodec` 及桌面端硬解初始化完整隐藏在建连 RTT 内，建连失败自动回收），且建连后立即启动 `video_task` 收包，不再等待 `label_rx` 阻塞。
- **服务端公网 IP 比对 + 客户端本地子网零等待竞速（`4cb5f86`）**：
  - 服务端 `/ws/agent` 记录被控端真实来源 IP（支持直连 `ConnectInfo` 与环回/可信反代 `X-Real-IP`/`X-Forwarded-For`），`POST /api/sessions` 比对控制端与被控端公网 IP（同公网 IPv4、同 IPv6 `/64` 或双私有内网保留直连提示；跨不同公网/运营商 CGNAT 直接省略不可达 `target_lan_addrs`），跨网省去 35 ms `LAN_HEAD_START` 并避免向无关内网发包。
  - 客户端同步新增 `has_matching_local_subnet()` 本地子网检测：无同网段网卡（如手机 4G/5G）时直接以 `0 ms` 并发竞速 WSS 与 LAN。

### Windows CLI 体验重构与 `--log-level` 支持

- **Windows `relaydesk-app.com` 控制台包装器、退出防残留与 `--log-level`（`f966ff4`）**：
  - Windows 发行包新增极简控制台子系统包装器 `relaydesk-app.com`（Visual Studio `devenv.com` 模式）：双击 `relaydesk-app.exe` 依然零黑框；在 PowerShell / CMD 中运行 `.\relaydesk-app -h` 或 `.\relaydesk-app --host-only` 同步等待子进程，彻底修复提示符抢行、重定向/管道失效以及 PSReadLine 吞掉 `Ctrl+C` 导致后台残留占用 `21121` 端口的问题；并通过 Windows Job Object（`KILL_ON_JOB_CLOSE`）与两段式 `Ctrl+C` 防止任何异常退出留下孤儿进程。
  - 修复 `AttachConsole` 覆盖已重定向文件/管道句柄的问题，直接运行 `.\relaydesk-app.exe` 时补前置换行缓解粘行；`--host-only` 监听 `Ctrl+C`/`Ctrl+Break`/`Ctrl+Close` 与服务停止事件，并限制 Tokio 运行时收尾超时。
  - 为 `relaydesk-app` 与 `relaydesk-server` 统一新增 `--log-level <LEVEL>`（支持 `off`/`error`/`warn`/`info`/`debug`/`trace` 简写展开至 RelayDesk 自身 crate 或完整 `RUST_LOG` 表达式，非法拼写立即报错；服务端同步支持 `RELAYDESK_LOG_LEVEL`）以及 `-V`/`--version`。

### 画质设置收口与持久化

- **画质模式统一收口至「设置 → 画质与外观」（`8dc267b`、`ace9770`）**：
  - 在「设置 → 画质与外观」顶部新增四档分段选择器（**自动 / 流畅 / 均衡 / 高清**）并直观展示每档码率与帧率参数，选择后自动持久化到 `config.json`、立即同步所有已打开会话并作为新连接及断线重连的默认画质。
  - 移除桌面端「显示」弹窗（标题更新为「显示设置」）与移动端「更多」菜单中的重复画质切换入口，仅保留「连接详情」中的只读状态展示。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.23-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，新增跨公网源 IP 比对优化首帧与 `--log-level`/`-V`） |
| `relaydesk-app-v0.6.23-windows-x86_64.zip` | Windows 10/11 客户端（含 `relaydesk-app.com` 控制台包装器与 `Ctrl+C` 防残留、预热期预编首帧 IDR、并行解码器预热、统一画质设置与 `--log-level`） |
| `relaydesk-app-v0.6.23-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / Wayland PipeWire / X11，含预热首帧 IDR、并行解码器预热、子网零等待竞速、统一画质设置与 `--log-level`） |
| `relaydesk-app-v0.6.23-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含并行预创建 MediaCodec 解码器、跨网 0ms 直连中继与统一画质设置，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.22

发布 **RelayDesk v0.6.22**（2026-12-29）—— 落地**事件驱动 Media Foundation 异步编码与跨会话共享 D3D11/MFT 预热缓存**进一步压缩首帧与重连延迟，升级至 **协议 v2** 并完成**服务端、核心编解码/采集、文件传输与发布门禁**的全方位安全与稳定性加固。

> **⚠️ 升级注意（协议 v2）**：本版本将通信协议由 v1 升级为 **v2**（新增下载冲突策略并在握手阶段严格校验协议版本），**Windows / Linux / Android 需同步升级至 `v0.6.22`** 才可互连。

### 首帧/重连加速与编解码性能优化

- **事件驱动 MF 异步等待与 NV12 解码 UV 缓冲复用（`d04088b`）**：
  - 将 Windows Media Foundation 异步硬编的事件获取由 `GetEvent(NO_WAIT)` + `sleep(1~2ms)` 轮询重构为基于 `IMFAsyncCallback` 的 **`BeginGetEvent` + `Condvar::wait_timeout`** 事件驱动等待，彻底消除每帧休眠过冲与旧版 Windows `15.6ms` 定时器抖动，同时保留有界超时且零循环引用。
  - `MfH264Decoder` 新增可复用 `uv_scratch` 暂存缓冲（`nv12_to_bgra_with_scratch`），消除 DXVA 带步长 NV12 表面解码时每帧约 1MB 的重复堆分配与归零开销。
- **跨会话共享 D3D11 设备与待命 MFT 探针缓存（`3af78d1`）**：
  - 被控端启动即后台预热多线程安全（`SetMultithreadProtected(true)`）共享 D3D11 设备、DXGI Device Manager 与 1 个未激活的待命 `IMFActivate` 探针，会话结束后台自动补货；空闲待命不占 GPU 显存与硬编会话额度。
  - DXGI 桌面采集与 Media Foundation 硬件编码共享健康 D3D11 设备，消除首连与重连时重复创建设备/枚举 MFT 的竞争耗时；内置 `GetDeviceRemovedReason()` TDR 自愈失效、多 GPU / 锁屏桌面切换自动回退新设备，以及 Host 停止/退出时幂等清空缓存以便笔记本独显及时休眠。

### 协议 v2 与安全加固

- **协议 v2、文件传输边界防护与剪贴板上限（`781579d`）**：
  - 升级 `PROTOCOL_VERSION = 2` 并在握手阶段严格校验协议版本，明确拒绝不兼容旧版连接。
  - `FileDownloadRequest` 支持冲突处理策略；强化控制端文件传输路径边界校验并限制剪贴板 PNG 图片尺寸与体积上限。
- **服务端限流、无锁 Argon2 与会话生命周期加固（`b5f98ab`）**：
  - 加固登录与接口限流机制，将 Argon2 密码哈希移出持锁路径避免阻塞并发请求，并收紧中继会话生命周期与资源清理。

### 核心稳定性、Wayland 默认启用与工程门禁

- **核心采集与编解码稳定性加固（`f2c8ef5`）**：
  - 加固 NV12 步长/裁剪转换、Media Foundation 异常路径 `ShutdownObject` 生命周期释放、Windows 提权 IPC / DXGI 捕获、Linux Wayland PipeWire 采集与隐私黑屏逻辑。
- **UI 修复、Wayland 默认特性与 CI/Release 门禁收紧（`4976e42`、`b7739ae`）**：
  - 修复控制台复制状态提示在组件卸载时触发的 `flash_copied` panic；默认启用 Linux `wayland-pipewire` 特性；精简构建矩阵（移除 macOS 构建目标）并新增 `--locked` 锁文件同步、标签与 `Cargo.toml`/`nsh.json` 版本强一致校验。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.22-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，含限流/无锁 Argon2/会话生命周期加固） |
| `relaydesk-app-v0.6.22-windows-x86_64.zip` | Windows 10/11 客户端（含事件驱动 MF 异步编码、跨会话共享 D3D11/MFT 预热加速、NV12 解码缓冲复用、协议 v2 与核心稳定性加固） |
| `relaydesk-app-v0.6.22-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / 默认启用 Wayland PipeWire / X11，含协议 v2、文件传输安全约束与稳定性加固） |
| `relaydesk-app-v0.6.22-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含协议 v2、下载冲突策略、传输目录边界防护与 UI 修复，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.21

发布 **RelayDesk v0.6.21**（2026-12-29）—— 深度重构 **Windows Media Foundation 硬件编码器首帧预热与低帧率画质/码控**、启用 **TLS 会话复用与 HTTP/1.1 Keep-Alive 连接池**进一步压缩中继首帧延迟，并全面**美化远端文件界面（右侧竖三点操作菜单）**与新增**连接详情一键复制**。

### 中继首帧加速与清晰度深度优化

- **消除 Media Foundation 双重初始化并并行预热编码器（`8696ee9`）**：
  - `MfH264Encoder::new()` 探测创建的 D3D11 设备、DXGI Device Manager 与 `IMFActivate` 直接保留至首次 `ensure_encoder()` 激活，分辨率切换亦复用 D3D11 设备，省去重复枚举与二次初始化耗时。
  - 被控端收到中继邀请后通过 `PrewarmedSession` 在后台线程并发初始化 DXGI 采集并 `prewarm(w, h)` 硬件 H.264 编码器，与中继双通道 WSS 握手完全并行，消除原约 300ms 串行编码冷启动延迟。
- **MF 编码器码控/Profile/墙钟 PTS 与两阶段异步冲刷精修（`44c4888`）**：
  - 启用 `PeakConstrainedVBR`（回退 `CBR`）、显式配置 `MaxBitRate`/`BufferSize`/`QualityVsSpeed`、关闭 B 帧、开启 CABAC 与长 GOP（60s），按 `High → Main → Base` 降级选择 Profile 并在 `SetInputType` 后回设关键属性。
  - 引入真实墙钟 `WallClockPtsTracker`，修正低帧率（如 8fps）下固定 33ms 步长导致的硬件码控误判与 1080p 低码率发糊问题。
  - 将 `StaticRefinementTracker` 升级为两阶段状态机：异步硬件管线先冲刷滞留帧（`AsyncDrain`），再基于复用 NV12/YUV 的 `encode_repeat()` 进行静止画面清晰度收敛补帧（`ClarityPass`，队列满自动让步、连续无输出提前收敛），显著提升静止桌面与文字锐度。
- **缩短 LAN 探测等待并启用 TLS 会话复用与 HTTP 长连接池（`18e2781`）**：
  - 将 Happy-Eyeballs 的 `LAN_HEAD_START` 从 `120ms` 降至 `35ms`（真局域网仍在 `400ms` 竞速窗口内优先直连，跨网移动中继少空等 85ms）。
  - 按证书校验策略（及 SNI 覆盖目标主机）缓存 `rustls::ClientConfig` 开启 TLS 1.3/1.2 会话票据复用，并为 `RelayApiClient` 新增 HTTP/1.1 Keep-Alive 连接池与断链无感重试，压缩信令与双通道 WSS 建连 RTT。

### 远端文件美化与连接详情调试优化

- **远端文件面板视觉重构与竖三点 (`⋮`) 操作菜单（`27b555b`）**：
  - 取消每行下方平铺的「下载 / 重命名 / 删除」按钮墙，改为清爽单行列表：按文件类型配色的圆角图标块、单行省略文件名、大小与修改日期副标题、右侧独立 **`⋮` 竖三点按钮**（驱动器条目显示 `›`）。
  - 点击文件或任意条目 **`⋮`**（桌面端亦支持右键）弹出带遮罩的操作菜单（Android 底部弹出卡片，桌面端居中卡片且支持 `Esc` 关闭），顶部预览文件名与元信息并提供下载（附 Toast 反馈）、重命名与删除确认；Android 返回键按菜单 → 重命名 → 新建文件夹 → 抽屉顺序逐层关闭。
  - 移动端改为浮层覆盖不再挤压远程桌面画布，整合圆角路径胶囊栏、按需展开的新建文件夹条与带进度条及「清除已完成」按钮的传输任务卡片。
- **连接详情一键复制与文本可选（`4368eab`）**：
  - 「连接详情」卡片补充展示画质模式，底部新增跨平台 **「复制连接详情」** 按钮（一键复制版本号、客户端/远端系统、设备名、传输通道、解码后端、画质、分辨率、帧率/延迟与实时码率，并伴随 Toast 与 `✓ 已复制` 状态反馈），同时数值支持桌面端直接框选复制。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.21-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖） |
| `relaydesk-app-v0.6.21-windows-x86_64.zip` | Windows 10/11 客户端（含 MF 编码器并行预热/码控与墙钟 PTS 修复、两阶段静止清晰度收敛、TLS/HTTP 复用、新版远端文件与连接详情一键复制） |
| `relaydesk-app-v0.6.21-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全量中继建连加速、静止精修、新版远端文件与连接详情一键复制） |
| `relaydesk-app-v0.6.21-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 35ms LAN 竞速与 TLS/HTTP 复用、新版远端文件竖三点菜单与连接详情一键复制，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.20

发布 **RelayDesk v0.6.20**（2026-12-28）—— 聚焦**中继首帧与多屏切换加速**、**移动网络清晰度与滚动锐化优化**、**Android 触控缩放与远端文件防误触体验打磨**，并强化**服务端密码复杂度策略**与运维排查文档。

### 中继首帧加速与清晰度优化

- **中继首帧与多屏切换低延迟优化（`bb56879`）**：
  - **LAN / WSS Happy-Eyeballs 竞速**：客户端仅给局域网直连 120ms 先行窗口，快速失败立即切中继、外网私网 IP 静默丢包时 120ms 后即并发启动 WSS 中继，局域网仍保持零中继直连、外网首帧省去约 280~300ms。
  - **被控端并行预热与无阻塞硬件编码预热**：收到中继会话邀请后立即后台并行初始化采集与输入后端，将 Windows DXGI 初始化隐藏在网络握手 RTT 内；异步硬件编码器（MediaFoundation MFT）首帧预热期间跳过阻塞采集与 33ms 帧节拍休眠，更快吐出首个 IDR。
  - **Win10 静止首帧一次性 GDI 快照 & 切屏复用 D3D11 Device**：健康 DXGI 屏幕（初连或切换至静态副屏）静止 45ms 后抓一帧 GDI 快照直接首帧出图且不切入 GDI 模式（保留无头低分辨率自动插虚拟屏逻辑）；多屏切换时同适配器复用 D3D11 Device 减少重建耗时。
  - **Android 硬解轮询加速**：将 `MediaCodec` 异步输出轮询步长由 `50ms` 降至 `10ms`。
- **相对 RTT 基准 ABR 与滚动静止后精修补帧（`9e3941e`）**：
  - **相对 RTT 基准 ABR**：`AbrController` 改为 15 样本滑动最小底噪 RTT（忽略握手前 `0ms` 采样），按相对延迟膨胀与丢帧调控码率，最低码率底线提升至 `1.0 Mbps`，无丢帧且膨胀 `<30ms` 连续 2 个周期（4s）即按比例快速回升，解决 60~90ms 移动中继轻抖动降码后永久卡在低画质的问题。
  - **滚动静止后自动精修补帧**：`StaticRefinementTracker` 在 DXGI 等空闲跳帧采集器经历快速滚动/连续动态后静止约 160ms 与 +180ms 时，利用缓存帧自动补编 2 帧低开销 P 帧洗清高 QP 模糊文字，零散操作不触发且静止后保持零流量。

### 移动端交互、UI 精简与服务端安全

- **移动端双指中心锚点缩放修复（`e513d1f`）**：修复 Android 双指捏合缩放焦点偏移、Canvas 局部坐标映射、单帧缩放倍率上限及分辨率变化后的视口平移边界钳制，双指放大小角落细节精准跟随手指中心。
- **远端文件抽屉防误触优化（`2ef7146`）**：移动端文件/文件夹行放大至全宽 `44px` 触控高度（`18px` 图标 / `14px` 文字）并在「下载 / 重命名 / 删除」按钮上方增加分隔线与间距；桌面端文件行同步与 `32px` 操作按钮等高对齐。
- **彻底移除冗余「刷新画面」按钮（`3e22d05`）**：移除桌面显示菜单与移动端更多菜单中的手动「刷新画面」入口、双语文案与无调用方的 `ViewerHandle::request_keyframe()`（保留底层协议与自动恢复机制）。
- **服务端密码复杂度强化与错误链透传（`d5802af`、`28e4b01`）**：`relaydesk-server` 强制要求管理员/普通用户密码长度至少 8 位且同时包含大写字母、小写字母与数字（前后端一致校验）；登录与设备刷新失败展示完整底层错误链，方便定位网络/TLS 问题。
- **部署与排障文档完善（`10d4b3e`、`ad51891`、`1714334`）**：补充 `/root/relaydesk` 最简 systemd + Caddy 部署指南、`curl.exe --tlsv1.2 --http1.1` SNI 阻断探测命令，并清理 README 历史残留与代码全面对齐。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.20-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，强化 8+ 位大小写+数字密码策略） |
| `relaydesk-app-v0.6.20-windows-x86_64.zip` | Windows 10/11 客户端（含中继首帧/多屏加速、静止首帧快照、切屏复用 D3D11、滚动后自动精修补帧与相对 RTT ABR） |
| `relaydesk-app-v0.6.20-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全量低延迟、ABR、文件抽屉与 UI 优化） |
| `relaydesk-app-v0.6.20-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含双指锚点缩放修复、中继首帧/切屏加速、相对 RTT ABR 与远端文件防误触优化，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.19

发布 **RelayDesk v0.6.19**（2026-12-28）—— 新增**「设置 → 关于」分组**展示应用版本与项目主页入口，并引入**性能优先的 Release 编译优化配置**（ThinLTO + 单代码生成单元 + 剥离本地符号表），在保持全量 `opt-level = 3` 性能的同时显著缩减各平台发行包与安装后硬盘占用。

### 本次更新

- **设置抽屉新增「关于 / About」分组（`309d535`）**：将设置底部配置文件路径收口进统一的「关于」卡片，展示自动跟随版本的 `RelayDesk vX.Y.Z` 徽章、作者 `GreyRaphael`、支持点击跨平台打开系统浏览器的项目主页 `https://github.com/GreyRaphael/RelayDesk` 以及一键复制按钮，并补齐双语文案与无头 UI 回归测试。
- **性能优先的 Release 构建瘦身（`71cf927`）**：在根 `Cargo.toml` 添加 `[profile.release]`（`opt-level = 3`、`lto = "thin"`、`codegen-units = 1`、`strip = "symbols"`），在不牺牲任何编解码/渲染热路径性能与 NSH `catch_unwind` 隔离的前提下，跨 crate 消除死代码与重复泛型单态化并剥离未用符号表，大幅降低 Windows / Linux / Android / 服务端发行包体积与磁盘占用。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.19-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，经 ThinLTO + strip 瘦身） |
| `relaydesk-app-v0.6.19-windows-x86_64.zip` | Windows 10/11 客户端（含设置「关于」分组与 ThinLTO 发行瘦身优化） |
| `relaydesk-app-v0.6.19-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含设置「关于」分组与 ThinLTO + strip 大幅瘦身） |
| `relaydesk-app-v0.6.19-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含设置「关于」分组与 ThinLTO 瘦身，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.18

发布 **RelayDesk v0.6.18**（2026-12-28）—— 聚焦**桌面与移动端界面交互精简**与**核心层结构收口**：移除顶栏与设置页冗余控件实现设置全自动即时保存、合并首页设备刷新入口、本机卡片操作按钮紧凑图标化，并清理核心与 UI 层死代码、重复样板及过长会话函数。

### UI 交互精简与体验优化（`eb6b16f`）

- **顶栏去重精简**：移除顶部栏与设置页重复的语言（`中文/EN`）和深浅色主题切换按钮，右侧仅保留「设置」入口，界面更聚焦。
- **设置抽屉取消「保存并应用」（全自动生效）**：移除底部吸底保存栏及冗余的中继服务器 / 代理 / SNI 表单，所有开关与偏好即时持久化；桌面端「本机显示名称」支持按回车或在关闭设置抽屉时自动校验保存并热重载主机；「中继服务器与账号」分区展示当前账号、服务器及只读 `Proxy / SNI` 摘要，已登录用户可直接点击「切换服务器 / 代理」进入登录页修改配置，取消返回不会丢失当前登录态。
- **首页操作栏合并**：将「刷新」与「扫描局域网」合并为单一带图标的「刷新」按钮，一键同时扫描局域网并按登录状态刷新中继设备列表。
- **本机状态卡紧凑图标化**：将局域网地址与 PIN 栏的密集文字按钮（复制 / 显示 / 隐藏 / 修改 / 更换）替换为带悬浮提示与无障碍标签的紧凑矢量图标按钮（复制成功短暂反馈绿色对勾；未设置 PIN 时保留醒目的「一键生成 PIN」主按钮）。
- **清理 UI 死代码**：移除 6 个零引用内联图标、15 个废弃双语文案键以及废弃的 `save_settings_inputs`、`has_unsaved_settings`、`Palette::primary_hover` 与 `SessionTab::register_temp_upload`。

### 核心层精简与代码结构收口（`2f84ca6`）

- **清理 7 个零引用死 API**：移除 `ws_client::connect_ws`、`host::run_host_session`、`ViewerHandle::{send_clipboard_text, set_auto_reconnect}`（及冗余的 `auto_reconnect` 原子字段）、`FileTransferEngine::set_default_download_dir`、`UiLanguage::short_label` 与 `Db::active_admin_count`。
- **消除参数膨胀与重复样板**：在 `viewer.rs` 中引入内部 `ViewerDriverChannels::pair()` 统一 `prepare_managed` 与 `start_with_transport_and_codec` 的通道初始化并消去 `run_viewer_transport` 的 11 参 `too_many_arguments`；在 `host.rs` 中以 `AgentLoopCtx` / `InvitedSession` 收口中继代理循环与受邀会话入参；在 `file_transfer/mod.rs` 抽取 `is_protected_remote_path` 与 `list_parent_with_error` 消除 4 处重复的受保护路径与目录回包逻辑。
- **拆分 `spawn_session` 长函数**：将 488 行的 `AppState::spawn_session` 拆分为 `SessionTab::new`（归属 `state/session.rs`）与独立的 `handle_viewer_event` 事件分发函数，显著提升状态层可读性与可维护性。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.18-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.18-windows-x86_64.zip` | Windows 10/11 客户端（含精简顶栏、免保存自动生效设置、统一刷新按钮、图标化本机状态卡与核心精简优化） |
| `relaydesk-app-v0.6.18-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全部 UI 交互精简与核心层收口优化） |
| `relaydesk-app-v0.6.18-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含精简顶栏、免保存设置与统一刷新按钮，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.17

发布 **RelayDesk v0.6.17**（2026-12-28）—— 聚焦**运行时体验强化与架构去重精简**：支持主机轻量配置**热更新不断线**、控制通道**键鼠输入优先调度**、Windows 服务**优雅退出重载**、防偷窥激活失败主动通知控制端，并完成核心会话主循环与 UI 状态机结构优化，同时实现全仓测试目标 Clippy 0 告警。

### 核心新能力与体验强化

- **主机轻量配置热更新（不踢断在线远控会话，`28d9d9c`）**：新增 `DirectTcpListener::set_static_token`、`LanDiscoveryHandle::update_meta` 与 `HostEngine::try_update_live_config`；修改局域网直连 PIN、防偷窥黑屏开关或纯局域网设备名时原位生效，不断开正在进行的远控会话（仅当端口、中继地址、认证凭据或编码器变更时才重启监听）；新增 E2E 回归测试验证热切换 PIN 后旧会话持续推流、旧 PIN 失效、新 PIN 正常连入。
- **控制通道输入优先调度（`28d9d9c`）**：`host.rs` 与 `viewer.rs` 主控制循环改用 `tokio::select! { biased; ... }`，将键鼠点击/抬起/移动与光标事件置于高优先级分支，64 KiB 文件分块、TCP 隧道与剪贴板数据置于低优先级，消除传大文件时的鼠标与键盘卡顿抖动。
- **Windows 服务优雅重载与并发虚拟屏边界补全（`28d9d9c`）**：`RelayDeskService` 通过跨 Session 命名 Win32 Event（`Global\RelayDeskWorkerStop-*` + `--stop-event`）在重载或停服前给 `--service-worker` 1.5 秒优雅退出窗口，确保 `HostEngine::stop_and_wait`、`AutoVddLease` 与 `PrivacyBlackoutGuard` 正常释放后再按需强杀；放宽 `AutoVddLease::attach_if_active()` 条件覆盖并发会话进入 GDI fallback 的场景。
- **防偷窥激活失败主动通知与非阻塞启停（`28d9d9c`）**：`PrivacyCoordinator` 将防偷窥窗口启停移至 `spawn_blocking` 避免阻塞 Tokio 调度线程、支持会话中途实时开关黑屏；当所有防偷窥策略失败时主动向控制端发送 `HostNotice` 提示，消除静默失效带来的假安全感。

### 架构精简、状态收口与稳定性修复

- **清理废弃配置与冗余封装（`60c7953`）**：移除已失效的 `virtual_display` 配置字段与 `AUTO_VDD_ON_HEADLESS` 开关（保持旧 `config.json` 兼容解析）；收口仅被测试消费的 `ViewerSession` / `FileTransferEngine` / `codec` 重复重载 API；合并重复的 `now_ms`、`send_ctrl_reliable` 与 Windows Per-Monitor DPI 感知逻辑；清理 `tokio-tungstenite` 重复 TLS 特性与多余 workspace 依赖。
- **会话互斥浮层收口与移除冗余 `HostRuntime` 抽象（`4ccc381`）**：新增 `SessionPopover` 枚举将 5 个互斥浮层布尔统一为单一 `active_popover` 信号，消除 130+ 处手动互斥清零；删除多余的 `HostRuntime` trait / `IpcHostRuntime` / `HostRuntimeSlot`，在桌面桥接层改用 `enum ActiveHost` 并合并 `PlatformBridge::poll_host_state` 快照结构。
- **拆分巨型文件与会话主循环（`348a45f`、`871d88e`）**：将 8 个局部仪表盘临时 UI 状态从全局 `AppState` 下沉到局部组件；将 `state.rs` 与 `file_transfer.rs` 拆分为内聚子模块目录；将 `host.rs` 的 7 个采集控制原子收口为 `CaptureControl`，并从 `viewer.rs` 抽离独立可测的 `VideoDecodeWorker`。
- **边界修复、回归单测与全目标 Clippy 0 告警（`de78a2a`）**：修复 Android IME 800ms 重置超时撞上中文合成导致卡死（L4）及非 Windows 拒绝删除 `/` 时清空根目录列表（L1）；新增 `VideoDecodeWorker` 异步硬解稳态轮询与 IDR 回放降级单测、以及文件抽屉关闭会话弹窗防 Panic 回归单测；清零 `cargo clippy --workspace --all-targets -D warnings` 全部告警。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.17-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.17-windows-x86_64.zip` | Windows 10/11 客户端（含主机配置热更新不断线、输入优先调度、服务优雅重载与防偷窥失败通知） |
| `relaydesk-app-v0.6.17-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含主机配置热更新不断线、输入优先调度与全部重构优化） |
| `relaydesk-app-v0.6.17-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含输入优先调度、IME 合成超时修复与互斥浮层收口，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.16

发布 **RelayDesk v0.6.16**（2026-12-28）—— 修复关闭全屏远程终端后视频流无法恢复的高优先级回归，并补齐多会话自动虚拟屏租约挂接、多屏桌面主窗口显示器读取、桌面分辨率弹窗高度上限与国际化和冗余代码清理。

### 本次修复

- **修复关闭/退出全屏终端后远端画面永久暂停回归**：移除 `SessionTab::set_terminal_mode` 在 `Closed`/`Split` 分支中提前清零 `stream_paused_sent` 的逻辑，统一由根级 `sync_stream_paused` 响应式 `effect` 识别 `true → false` 并真正向被控端发送恢复推流指令（同时保持后台保活 Tab 暂停）；新增无头回归测试 `closing_full_terminal_resumes_active_tab_and_keeps_background_paused`。
- **补齐并发会话自动虚拟屏引用计数挂接**：在 `windows_vdd.rs` 新增 `AutoVddLease::attach_if_active()` 并在 `WindowsDxgiCapturer` DXGI 初始化成功且尚无租约时挂接已有活跃租约，避免多控制端并发接入无头 Win10 时先断开的一方误拔另一方的虚拟显示器。
- **修复多屏桌面无头自动分辨率误读隐藏宿主窗口**：在 `root_shell` 缓存 `app_window("main")` 的 `WindowRef`，使 `viewer_physical_display_size_untracked` 优先读取主窗口所在副屏/显示器物理尺寸而非回退到隐藏宿主窗口。
- **补齐国际化、弹窗布局与死代码清理**：局域网设备未配置 PIN 的提示 Toast 接入双语 `i18n`；修复桌面端分辨率弹窗 `.max_h(480px)` 被 `.max_h_full()` 覆盖的问题；清理未再使用的 `AppState::vdd_count` 与 `PlatformBridge::{active_windows_vdd_count, plug_windows_vdd}`，消除设置与 UAC 轮询中的无效 Win32 枚举。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.16-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.16-windows-x86_64.zip` | Windows 10/11 客户端（含多会话自动虚拟屏租约补齐、全屏终端恢复推流与多屏分辨率读取修复） |
| `relaydesk-app-v0.6.16-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全屏终端恢复推流与多屏分辨率读取修复） |
| `relaydesk-app-v0.6.16-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（修复退出远程终端后画面无法恢复推流的回归，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.15

发布 **RelayDesk v0.6.15**（2026-12-27）—— 修复 `v0.6.14` Windows 编译遗漏 `pub` 可见性错误（`v0.6.14` 的 Linux 与 Android NDK `MediaCodec` 构建均已一次通过；本版本包含 `v0.6.14` 全部 P0/P1/P2 修复并恢复三端发布）。

### 本次修复

- **修复 `WindowsDxgiCapturer` 可见性（`crates/relaydesk-core/src/platform/windows.rs`）**：恢复 `pub struct WindowsDxgiCapturer`，消除 `open_windows_host_session` 与 `platform/mod.rs` 的私有类型编译错误。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.15-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.15-windows-x86_64.zip` | Windows 10/11 客户端（含防偷窥 C1 修复、自动虚拟屏引用计数/对齐 UB 修复与全部 P0–P2 修复） |
| `relaydesk-app-v0.6.15-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全部 P0–P2 修复） |
| `relaydesk-app-v0.6.15-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 `MediaCodec` H2/M9 全面修复与横屏滚动优化，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.14

发布 **RelayDesk v0.6.14**（2026-12-27）—— 全面落地 `v0.6.7`→`v0.6.13` 深度审查的 P0/P1/P2 修复，涵盖 **Win10 防偷窥回退消息循环毒化（C1）**、**文件弹窗关闭会话 Panic（H1）**、**Android `MediaCodec` 解码与稳态轮询（H2/M9）**、**TLS SNI 风险提示与隐藏旧字段清理（H3）**、**自动虚拟屏引用计数与对齐 UB（H4/H5/M10）**、**UDP 发现端口重绑竞态（H6）** 以及多项 UI/传输边界修复。

### P0 修复（崩溃、隐私泄露、安全与核心解码）

- **Win10 防偷窥回退策略毒化消息循环（`e26a82d`，C1）**：新增线程局部 `COMMITTED_BLACKOUT_HWND` 仅允许最终提交窗口在 `WM_DESTROY` 时触发 `PostQuitMessage(0)`；进入消息循环前 `PeekMessageW(..., WM_QUIT, WM_QUIT, PM_REMOVE)` 清空残留退出消息；循环改为 `GetMessageW(...).0 > 0` 防 `-1` 死循环；`WinBlackout` 增加 `alive: Arc<AtomicBool>` 避免向已销毁/复用 `HWND` 发消息。
- **文件选择器与删除弹窗关闭会话 Panic（`53bb37e`，H1）**：4 处原生弹窗（`pick_files` / `open_files` / `open_folder` / 删除确认）在 `.await` 返回后先校验 `tab_is_closed()`（`closing || !owner.is_live()`），移动端取消选文件（`picked.is_empty()`）直接返回不误弹 Toast。
- **Android `MediaCodec` 硬解修复与加固（`9201f5d`，H2/M9）**：`drain_latest_output` 改为 deadline 预算 + `OutputBufferGuard` RAII 释放，并在 `OUTPUT_FORMAT_CHANGED` 时先释放旧格式帧且保留超时预算；`teardown`/`configure_and_start` 重置 `emitted_any`、配置 `max-input-size`、纯 `[SPS, PPS]` 配置包直接返 `Ok(None)`；补全 `dequeueInputBuffer < 0` 排空重试与报错回落、`getInputBuffer` null 归还、SPS 缩放表溢出防护、crop 与 `stride`/`slice_height` 校验、resize 要求新 SPS+PPS 配对及偏移 `checked_mul`/`checked_add`；`viewer.rs` 新增稳态 `hw_pending_since` 异步轮询（上限 400ms）并仅用 IDR 覆盖回放缓存 `last_idr_nal`。
- **TLS SNI 风险透明化与隐藏旧配置清理（`900a834`，H3）**：切换服务器或 TLS 模式时清空隐藏的 `tls_cert_sha256` 与 `tls_insecure_skip_verify`；`ws_client.rs` 在无指纹 skip-verify 分支打印 `warn!`；登录页与设置页在填写 `tls_sni_override` 且未配置指纹时展示简洁琥珀色风险提示。
- **无头自动虚拟屏恒定开启（`ad0f648`，H4）**：`host.rs` 恒定调用 `set_auto_virtual_display(true)`，避免 `<= v0.6.11` 老用户遗留 `"virtual_display": false` 且无 UI 开关可恢复。

### P1 / P2 修复与打磨

- **虚拟屏引用计数、错误区分、对齐 UB 与安装回滚（`072106a`，H5/M10）**：新增进程级 `AutoVddLease` 引用计数避免多会话互相拔屏；仅在 DXGI 确认无输出（`no attached display output found`）时自动插屏（锁屏/UAC/RDP 不误插）；无头低分 GDI 回落时补试一次 `AutoVddLease`；`apply_windows_display_resolution` 透传 `allow_null_fallback` 防多屏误改主屏；`open_vdd_device_path` 改用 `Vec<u32>` 消除 1 字节对齐强转 UB，驱动安装失败时回滚孤儿设备节点。
- **UDP 发现端口重绑竞态与 `DisplayList` 重试（`237871a`，H6/L9）**：新增 `LanDiscoveryHandle` + `DiscoverySocketGuard` 确保先 drop `UdpSocket` 再通知，`HostEngine::stop_and_wait()` 并行等待 TCP/UDP 关闭，`InProcessHostRuntime::stop()` 改为阻塞等待；新增 20 次连续 UDP 重绑压测；仅在 `try_send(DisplayList)` 成功时更新缓存状态。
- **文件传输取消/预启动失败事件与并发边界（`2611017`，M2/L1/L2）**：`FileTransferCancel` 清理 `pending_outgoing` 并对 `download_pending_names` 补发 `Failed`；`FileTransferFinish` 对预启动失败/空目录下载补发 `Failed`/`Completed`（附回归单测）；`Drop` 顺手清理空剪贴板批次目录；`ClipboardWorker::apply_text()` 检查通道断开；`ViewerHandle::send_control()` 在清理旧抬起事件时持锁包裹 `try_send`。
- **UI 交互、配置切换、横屏滚动与工具栏细节（`378adc1`，M1/M3–M8/L3/L5–L8/L10）**：修复 `decide_headless_auto_res` 德摩根律错误并支持 `1366×768` 笔记本与竖屏手机（补全边界单测）；`shutdown_all` 延迟释放会话 `Owner`、`exit_app` 轮询等待 `unfullscreen`；`apply_config_path_switch` 在账号/服务器变更时递增代际号、清旧设备列表并按需刷新；`set_lan_pin` 保存失败回滚、`toggle_host` 检查 PIN 保存结果、`sign_out` 仅在成功时弹退出 Toast；`ViewerEvent::Connected` 回填 `saved_devices` 的 `os` 与占位名；UAC 轮询改为 60s 分段退避、合并期望且关闭设置页即停；`resolution_popover` 与 `mobile_more_sheet` 横屏支持滚动；补齐 `pin_prompt_modal` `Esc`、移动端文件抽屉触控取消与返回键收键盘；`desktop_toolbar` 将传输计数隔离到局部 `dynamic`；修正过时 `设置 → 系统服务` 提示并在服务重载后同步 `ipc_direct_port`。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.14-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.14-windows-x86_64.zip` | Windows 10/11 客户端（含防偷窥 C1 修复、自动虚拟屏引用计数/对齐 UB 修复与全部 P0–P2 修复） |
| `relaydesk-app-v0.6.14-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含全部 P0–P2 修复） |
| `relaydesk-app-v0.6.14-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 `MediaCodec` H2/M9 全面修复与横屏滚动优化，持久签名可直接覆盖升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.13

发布 **RelayDesk v0.6.13**（2026-12-27）—— 修复 **开启「允许远程控制」时保存设置触发的端口占用竞态** 与 **收藏/最近记录显示「未知系统」**，并合并精简 **Windows 增强功能（后台服务 + 虚拟显示器）** 设置面板。

### 修复

- **修复重载被控端时 `21121` 端口占用竞态（`803752d`）**：`DirectTcpListener::shutdown()` 原先仅调用异步非阻塞 `AbortHandle::abort()`，在 `InProcessHostRuntime::start()` 立即重新 `bind` 时旧 socket 尚未释放。现通过 `AcceptSocketGuard` 显式先 drop `TcpListener` 再发送关闭通知，新增 `shutdown_and_wait()` 与 `HostEngine::stop_and_wait()` 等待释放后再重绑；重载失败时同步 `host_running` 与真实 `host_status`（补充多线程连续 30 次重绑压测）。
- **修复「收藏与最近使用」局域网直连记录显示「未知系统」（`83accfc`）**：新增 `connect_lan_with_os()` 并在 `PinPrompt::ConnectLan`、局域网发现及收藏列表中透传 `os`；扫描局域网完成时自动为已保存但 `os` 为空的直连记录回填系统类型（仅在有变更时写回 `config.json`）；同步修正未设置 PIN 提示中的旧文案（`「设置」` → `首页`）。

### 优化

- **合并精简 Windows 增强功能设置（`ea76ce9`）**：将「Windows 后台服务」与「Windows 虚拟显示器」合并为单个「Windows 增强功能」分组；未运行/未安装时仅显示 `安装服务（管理员）` / `安装驱动（管理员）`，运行中/已就绪时仅显示 `卸载服务（管理员）` / `卸载驱动（管理员）`；移除「刷新状态」「添加虚拟屏」「移除虚拟屏」与手动自动插屏开关（无头机默认自动按会话维护 1 块虚拟屏），并在打开设置页与拉起 UAC 成功后自动轮询刷新状态。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.13-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.13-windows-x86_64.zip` | Windows 10/11 客户端（含端口重载竞态修复、精简 Windows 增强功能面板与收藏系统类型修复） |
| `relaydesk-app-v0.6.13-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含端口重载竞态与收藏系统类型修复） |
| `relaydesk-app-v0.6.13-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（持久签名，可直接覆盖升级 `v0.6.12`） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.12

发布 **RelayDesk v0.6.12**（2026-12-27）—— 修复 **Android `MediaCodec` 静止桌面误回落 OpenH264** 与 **Win10 防偷窥黑屏遮罩 `0x80070008` 激活失败**，简化 **TLS SNI 伪装配置（对齐 `wstunnel`）**，默认开启 **无头主机自动插入虚拟屏**，移除设置页重复的局域网 PIN 配置，并补充中继服务器部署文档。

### 修复

- **修复 Win10 防偷窥黑屏遮罩 `0x80070008` 激活失败（`79a087b`）**：针对 Win10 21H2（`19044`）上对未初始化 `WS_EX_LAYERED` 窗口调用 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 报 `ERROR_NOT_ENOUGH_MEMORY (0x80070008)` 的问题，新增 3 级安全回退策略（`layered-init-first` → `non-layered-then-layer` → `minimal-popup-then-style`），全程保持窗口隐藏直至通过 `GetWindowDisplayAffinity` 二次校验后才显示；补充显式 `WM_ERASEBKGND` / `WM_PAINT` / `UpdateWindow` 确保纯黑绘制，并打印实际命中策略与各策略真实 Win32 错误码。
- **修复无头静止桌面下 Android `MediaCodec` 误回落 `OpenH264`（`9d68773`）**：为 `VideoDecoder` 增加 `poll_output()` 轮询接口并在 `viewer.rs` 中将盲等改为 `50ms` 非阻塞轮询（首次输出超时 `150ms`、回落等待 `1500ms`），避免远端静止桌面只发 1 帧 IDR 时误判硬解失败。

### 新增与优化

- **简化 TLS SNI 伪装配置（`5f04820`）**：登录页与设置页「高级网络选项」移除「服务端证书 SHA-256 指纹」和「跳过 TLS 证书校验」，仅保留 HTTP 代理与 TLS SNI 伪装域名；填写 `tls_sni_override` 且未手动配置 `tls_cert_sha256` 时自动跳过 CA/域名校验（对齐 `wstunnel`），未填 SNI 的普通域名仍走严格 CA 校验；`config.json` 手动配置的 `tls_cert_sha256` 仍保留最高优先级。
- **默认开启「无头主机连接自动插入虚拟屏」（`39faefc`）**：`AppConfig::virtual_display`（含缺省反序列化）与 `AUTO_VDD_ON_HEADLESS` 初始值同步改为 `true`（仅在无物理显示器且已安装 `usbmmidd_v2` 时生效；旧配置显式为 `false` 时保留原值）。
- **移除设置页重复的「局域网直连 PIN 码」输入（`b7ad53d`）**：统一在首页维护本机 PIN 码，清理冗余 `lan_pin_input` 信号与脏检查，并同步更新局域网握手未设置 PIN 时的提示文案。
- **完善中继服务器部署文档（`b9adb4a`）**：在 `README.md` 固化四种部署模式（Caddy 反代、自签 SNI 伪装、自定义 PEM、内网 HTTP）、TLS 校验速查表、参数/环境变量、CLI 账号管理、systemd 与 `/healthz` 健康检查用法。

### 其他

- 自本版本起启用持久化 Android 签名 keystore（GitHub Secrets），后续升级安装 APK 无需再卸载重装（首次从旧随机签名 APK 升级需卸载一次）。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.12-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.12-windows-x86_64.zip` | Windows 10/11 客户端（含防偷窥 `0x80070008` 修复、默认开启无头自动虚拟屏与 TLS SNI 简化） |
| `relaydesk-app-v0.6.12-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含 TLS SNI 简化与设置页精简） |
| `relaydesk-app-v0.6.12-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 `MediaCodec` 静止桌面轮询修复与持久签名） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.11

发布 **RelayDesk v0.6.11**（2026-12-27）—— 修复 `v0.6.10` Windows 编译借用错误（`v0.6.10` 的 Linux / Android `MediaCodec` 构建与 ELF 校验均已通过，仅 Windows 因 `probe_raw` 闭包借用 `E0502` 未发布产物；本版本包含 `v0.6.10` 全部变更并恢复三端发布）。

### 本次修复

- **修复 Windows `enumerate_windows_display_modes` 借用冲突（`crates/relaydesk-core/src/platform/windows.rs`）**：将 `probe_raw` 闭包改为显式传入 `out: &mut BTreeSet<(u32, u32)>`，消除 `set.len()` 与闭包可变借用之间的 `E0502` 编译错误。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.11-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.11-windows-x86_64.zip` | Windows 10/11 客户端（修复 `v0.6.10` Windows 借用编译问题，含 Win10 无头分辨率探测修复、`usbmmidd_v2` 与 Windows 服务） |
| `relaydesk-app-v0.6.11-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含 `v0.6.10` 全部修复与优化） |
| `relaydesk-app-v0.6.11-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含多显示器切换与 `MediaCodec` H.264 硬解自动回落 `OpenH264`） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.10

发布 **RelayDesk v0.6.10**（2026-12-27）—— 为 Android 控制端补齐 **多显示器切换入口** 与 **`MediaCodec` H.264 硬件解码（自动回落 OpenH264）**，并修复 **Win10 无头 `640×480` 分辨率探测与控制端自动升级/提示**。

### 新增与优化

- **Android 移动端多显示器切换入口（`8cd3aa1`）**：在移动端「更多」面板（`mobile_more_sheet`）与「远端分辨率」弹窗（`resolution_popover`）中，当远端显示器数量 `> 1` 时展示 `屏1 / 屏2 …` 切换按钮（点击即调用 `select_display` 并收起浮层），单屏不占位；补齐无头 Android 自动化测试。
- **Android `MediaCodec` H.264 硬解（`3bdb43d`）**：新增 `crates/relaydesk-core/src/codec/mediacodec_codec.rs`（基于 NDK `libmediandk.so` / `ndk-sys`，无额外 `.so` 打包），支持 Annex-B 3/4 字节起始码与 SPS/PPS 提取、Exp-Golomb SPS 分辨率解析与分辨率变更自动重配置、包含式 `crop-*` 裁剪、`low-latency` / `priority` 实时解码提示、NV12（含 `0x7FA30C04` 线性格式）与 I420 转换；规避 `yuvutils-rs 0.8.3` 在 `stride > width` 时的上游尺寸校验 bug（`stride == row_width` 零拷贝，`stride > row_width` 自动紧密重排）；遇到不支持的色彩格式或异常时自动回落 `OpenH264Decoder`。
- **Win10 无头 `640×480` 分辨率探测与控制端自动升级/提示修复（`e56445c`）**：
  - 被控端 `windows.rs` 修复 `find_primary_display_device_name()` 优先选取 `ATTACHED_TO_DESKTOP` 设备；`enumerate_windows_display_modes()` / `apply_windows_display_resolution()` 使用干净 `DEVMODEW` 先测原刷新率再去掉 `DM_DISPLAYFREQUENCY` 重试，单屏无头回落时追加 `PCWSTR::null()` 探测并补充 `1280×1024` / `1024×768` / `800×600` 预设；自动挂载虚拟屏后等待次数提升至 `25 × 120ms`。
  - `host.rs` 改为监听 `(is_headless, dimensions, displays.len())` 变化，远端中途挂载虚拟屏/HDMI 欺骗器后无需重连即可推送新的 `DisplayList`。
  - 控制端新增 `viewer_physical_display_size*()` 读取本地显示器真实物理分辨率（`displays()`），修复默认 `1160×740` 窗口挡死 `target_w >= 1440` 的退化，并同步修复「匹配本地」按钮；仅暴露 `640×480` 时弹一次提示（不消耗 `auto_res_tried`），远端后续暴露更高模式时可立即自动升级。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.10-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.10-windows-x86_64.zip` | Windows 10/11 客户端（加固无头分辨率探测、`DisplayList` 动态刷新与控制端物理分辨率匹配，含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.10-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含分辨率匹配与 `DisplayList` 刷新修复） |
| `relaydesk-app-v0.6.10-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（新增多显示器切换与 `MediaCodec` H.264 硬解自动回落 `OpenH264`） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.9

发布 **RelayDesk v0.6.9**（2026-12-27）—— 修复 **`v0.6.8` Windows 平台 CI / Release 编译失败**（因 `v0.6.8` 的 `Build (windows-x86_64)` 未通过，远端未生成 `v0.6.8` Release 产物；本版本包含 `v0.6.8` 全部 P0/P1/P2 修复与重构内容，并恢复三端发布）。

### 本次修复

- **修复 Windows `ServiceResponse` 私有导入与模式匹配（`crates/relaydesk-app/src/main.rs`）**：将 `ServiceResponse` 改为从公开模块 `relaydesk_core::service_ipc::ServiceResponse` 导入，并在 `ServiceResponse::Status` 匹配分支补齐 `..` 以忽略 `active_session_id` 字段（解决 `error[E0603]` 及隐藏的模式匹配缺字段错误）。
- **清理 Windows `key_grab` 多余导入（`crates/relaydesk-app/src/key_grab.rs`）**：移除 `mod imp` 中未使用的 `relaydesk_proto::ControlMsg` 导入，消除 Windows 编译告警。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.9-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.9-windows-x86_64.zip` | Windows 10/11 客户端（修复 `v0.6.8` Windows 编译问题，含 `v0.6.8` 全部修复、`usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.9-linux-x86_64.tar.gz` | Linux 客户端（GTK 4.14+ / PipeWire / X11，含 `v0.6.8` 全部修复与重构） |
| `relaydesk-app-v0.6.9-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（含 `v0.6.8` 全部修复与重构） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.8

发布 **RelayDesk v0.6.8**（2026-12-27）—— 全量代码审查后的 P0/P1/P2 三阶段修复与结构重构：补齐 **覆盖写入/目录与盘符路径防护、Win32 钩子防死锁、移动端 IME 与滚轮竞态、全屏锁定与 PIN 遮罩、会话独立 `Owner` 与后台暂停流、异步服务轮询**，完成 **`mobile_controls` / `session_view` 模块化拆分与 `SessionTab` 子结构重构**，并实现 **Clippy 零告警**。

### P0 高危与交互修复（`0c5c844`、`019d11b`、`acd3093`）

- **文件覆盖与取消队列安全（`0c5c844`）**：阻止 `Overwrite` 覆盖目录及目录 symlink / junction（防止已有目录被移入 `.rd-*.bak` 隐藏）；`cancel_and_pump` 补发 `TransferEvent::Failed` 并覆盖启动前下载取消。
- **Win32 系统键钩子防死锁与盘符建目录（`0c5c844`）**：Win32 `key_grab` 线程先调用 `PeekMessageW` 创建消息队列再回传 TID，并对 `PostThreadMessageW` 做有界重试消除启动/停止死锁；修复 `do_mkdir` 允许在 `C:\` 等盘符根目录新建文件夹。
- **Android IME 组合竞态与悬浮滚轮并发修复（`019d11b`）**：修复移动端 `IME_GRID` 组合期重置竞态（改用交替哨兵、800ms 超时兜底与 `sentinel_tail_deletes` 前向 `Delete`）；悬浮滚轮改用 `AtomicU64` 代际号防并发循环叠加；上传改为先入队再登记暂存、`Reconnecting` 清理暂存与中断传输，并补齐选完目录后的二次校验。
- **全屏锁定、PIN 遮罩/Esc 与认证测试隔离（`acd3093`）**：追踪 `pre_fullscreen_mode` 并在退出/关标签/进程退出前恢复，启动时通过一次性 `effect` 清理残留 `FullScreen`，并订阅 `win.on_mode_change` 反向同步 OS/WM 退出；将 `pin_prompt_modal` 提升至 `root_shell`（物理遮蔽 Windows/Linux 顶栏）且在输入框上补 `on_key_press("Escape")`；统一 `test_config_lock()` 隔离并消除 `refresh_devices` 401 竞态测试单跑失败。

### P1 稳定性、资源与安全加固（`278e047`、`113a364`、`8fa1d6f`）

- **核心钩子、路径/权限防护、剪贴板批次与释放时序（`278e047`）**：追踪 `key_grab` 合成修饰键并在停止时补发抬起、重连期间停用钩子、`window_focused` 直读响应式 `win.state()`；拦截 Unix `/` 及 Windows `\\?\C:\` / `C:\foo\..` 等根路径，非 Windows 不再伪造 `__drives__`，Unix `clear_readonly_file` 改用 `mode | 0o200`（仅属主可写）；补齐剪贴板多文件前置失败消息与 `Drop` 回收；剪贴板 worker 三态初始化缓冲早到图片/文本并统一 20 文件哈希口径；新 `down: true` 入队时清除 `pending_releases` 同键旧抬起；`TerminalClosed` 改可靠发送、TCP 隧道支持未加括号 IPv6。
- **异步服务轮询、会话 `Owner` 释放、后台暂停流与认证竞态（`113a364`）**：Windows Service 轮询合并为单次异步 `query_service_status()` 并同步 `direct_port`，配置切换在干净时同步表单、有未保存编辑时保留并告警、服务停止回退至 `initial_config_path()`；每个 `SessionTab` 拥有独立 `Owner` 并在关闭后下一帧释放（`MobileTouchUiState` 仅在移动端分配）；后台保活 Tab 自动 `set_stream_paused(true)`；修复登出关闭登录页重置 `signing_in`、重叠 `refresh_devices`（`devices_req_gen`）、换服清空旧 token、设置点击登录切回仪表盘、`set_lan_pin` 失败不覆盖错误提示、`pin_prompt_modal` 内嵌滚动及启动清扫孤儿上传暂存目录。
- **桌面失焦/终端回放 `Owner`、移动端手势回弹/返回顺序与打磨（`8fa1d6f`）**：分离桌面画布 `was_active` / `was_blocked` 状态，终端回放循环移至局部 `Owner` 并加卸载/关闭取消；断连重置 `terminal_mode`，切 Tab / 开设置 / 全屏终端时取消触控路由，双指缩放单指抬起再落指不再误发右键，16ms 方向键与 800ms 兜底定时器绑定局部 `Owner`；`handle_android_back` 优先关闭 `renaming_path` / `show_files` 并调用 `dismiss_keyboard()`；补齐 `Switch` 无障碍标签、滚轮死区降至 `1e-4`、统一 `on_file_drop` 与国际化文案、清除无用 `reset_utf16_len` 与冗余 `when`，并加固孤儿目录清扫跳过符号链接与设置保存失败不弹“已保存”。

### P2 结构拆分、性能隔离与 Clippy 零告警（`49e8cad`、`0ce4d39`、`b77560d`、`02e7dda`）

- **`mobile_controls` 与 `session_view` 模块化拆分（`49e8cad`、`0ce4d39`）**：将 `mobile_controls.rs` 拆分为 `mod` / `gestures` / `touch_router` / `ime` / `views` 并收口 `clear_transient_overlays()`；将 `session_view.rs` 拆分为 `mod` / `desktop_input` / `files_drawer` / `terminal_panel` / `popovers`，对外保持既有模块接口不变。
- **`SessionTab` 子结构重构（`b77560d`）**：将平铺字段按职责归并为 `FilesState`、`TerminalState`、`MobileState` 子结构，保留核心状态与既有辅助方法。
- **高频重建隔离与 Clippy 零告警（`0ce4d39`、`02e7dda`）**：桌面工具栏健康胶囊独立 `dynamic(...)` 隔离每秒 RTT/FPS 刷新，设置底栏改用 `computed(...)` 记忆脏状态并移除关闭按钮多余 `dynamic`；清理全部 Clippy 告警（`relaydesk-proto`、`relaydesk-core --lib`、`relaydesk-ui`、`relaydesk-app --no-default-features` 均零警告且无新增 `#[allow]`），并补齐剪贴板批次空 `batch-<id>` 目录回收。

### 保留观察项

- **Android 终端 `.send_composing(true)`**：需在真机中文输入法（Gboard/搜狗等）上复测预编辑字符行为。
- **桌面端多按键同时拖拽**：待 `nsh` 上游在鼠标移动事件中暴露完整按键位掩码后进一步支持。
- **无头 Linux `arboard` 初始化失败**：`WORKER_INIT` 阶段缓冲的早到剪贴板项在 `arboard` 无法打开时会转为 `WORKER_UNAVAILABLE` 并丢弃，属有意识取舍。
- **实机与 CI 验收项**：Windows `key_grab.rs` / Windows Service IPC 路径、Linux GTK 4 界面及 Android 实机软键盘/触控手势仍需在对应平台及 CI 上回归验证。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.8-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.8-windows-x86_64.zip` | Windows 10/11 客户端（`key_grab` 防死锁、动态异步服务轮询、覆盖/盘符安全传输与全屏锁定修复，含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.8-linux-x86_64.tar.gz` | Linux 客户端（PIN 遮罩/Esc、后台 Tab 暂停流、会话 `Owner` 释放、Wayland `restore_token` 保留与模块重构，支持 GTK 4.14+ / PipeWire / X11） |
| `relaydesk-app-v0.6.8-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（IME 哨兵竞态/滚轮代际/双指抬起回弹/返回顺序修复与剪贴板/上传暂存加固） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.7

发布 **RelayDesk v0.6.7**（2026-12-27）—— 全仓库深度缺陷审计与四批稳定性加固：覆盖 **核心数据安全与隧道/终端/剪贴板背压**、**Android 移动端 P0 触控/IME 交互**、**桌面端焦点/系统键钩子/全屏与滚轮**、以及 **Windows Service 运行时同步、配置不覆盖、设备列表竞态与地址解析收口**。

### 核心数据安全、终端、隧道与剪贴板稳定性（`63caa91`）

- **盘符根目录与符号链接安全防护**：阻止对 Windows 盘符根目录与虚拟路径 `__drives__` 执行删除、重命名、新建目录与下载；递归清除只读属性及收集待上传目录时均不再穿透符号链接，消除误删与越界风险。
- **原子化 `Overwrite` 覆盖传输与队列槽位修复**：覆盖写入改用 sibling `.part` 临时文件并原子提交（含 `.bak` 回滚与 `Drop` 清理），避免取消/出错/断线损毁已有文件；修复发送端 `cancel()`、读取出错或意外 `Ok(0)` 泄漏并发槽导致队列卡死的问题。
- **终端背压与 TCP 隧道泄漏修复**：`HostTerminalManager::write()` 队列满时不再静默杀掉 PTY shell，断开时补发 `TerminalClosed`；TCP 隧道消除满队列静默丢块（仅统计实际送达字节）并修复 `streams` / `active_conns` 泄漏。
- **剪贴板限流与控制背压保护**：限制 `ClipboardText` 8 MiB 安全上限（规避超 16 MiB 帧长断线），剪贴板文件改走队列限流，高背压下保留松键事件并清理失败批次残留。

### 移动端 P0 交互修复（`f69c494`）

- **修复输入激活模式双倍 `Enter`**：Android 输入激活模式下统一由 `on_submit` 发送 `Enter`，避免 `on_key_press` 与 `on_submit` 重复触发及锁存修饰键丢失。
- **独立多指触控路由与状态清理**：引入 `MobileTouchRouter` 重构悬浮 `L`/`R` 键与滚轮多指隔离，消除跨视图触控干扰并补齐内层 `when` 卸载清理；单指拖拽期间误触第二指不再误发右键。
- **IME 哨兵竞态、锁存键与返回键补全**：修复 `IME_GRID` 哨兵重置竞态；收起键盘或切换终端时清除 `Ctrl` / `Alt` / `Shift` / `Win` 与 `Fn` 锁存；`handle_android_back` 补判 `show_login`；断线/切换时统一清理残余弹窗、重命名栏与软键盘。

### 桌面输入、焦点、`key_grab` 与全屏修复（`41e7761`）

- **拖出卡键兜底与伪右键过滤**：根视图新增 `on_mouse_up` 兜底与 `pressed_button` 校对，防止拖出工具栏/抽屉/边缘卡键；过滤外部按入与无指针 UIA `on_context_menu`。
- **遮罩期间自动停用 `key_grab` 与焦点隔离**：打开设置抽屉、文件抽屉、隧道弹窗、全屏终端或断线遮罩时自动停用 `key_grab`、释放已按键并 blur 画布；设置抽屉支持 `Escape` 关闭与背景禁用/无障碍隐藏；异步自动聚焦前二次校验可见性与覆盖层状态。
- **`WH_KEYBOARD_LL` 钩子、全屏退出与浮点滚轮累积**：修复 Windows 系统键钩子修饰键顺序、`stop()` 释放被吞键、`dispatch_hook_key` 失败不改掩码，并统一由 `root_shell` 单一管理 `set_key_grab`；关闭全屏标签时自动恢复 OS 正常窗口模式；X11/Wayland 注入端加入浮点滚轮累积器消除小步进丢失。

### 应用壳层、状态同步与体验收口（`a6dbd33`、`8f4cea1`）

- **Windows Service 动态运行时同步**：服务安装/卸载后动态在 `InProcessHostRuntime` ↔ `IpcHostRuntime` 间切换；`host_running` 改由 `bridge.host_status()` 初始化，2 秒轮询同步 `service_running` / `config_path`；设置与账号变更统一走 `reload_running_host()` 并弹出错误提示（不再静默忽略）；服务运行期间关闭远程控制开关会提示前往设置停止/卸载。
- **配置保护、设备竞态与退出行为**：`save_config()` 合并保留 Wayland `restore_token` 防止覆盖；`refresh_devices()` 增加 `auth_gen` 代次防登出后旧响应回写，并自动处理 HTTP 401 登出提示；`on_close_press` 收到 `CloseReason::System` 时正常退出而非缩进托盘。
- **文件、终端、重连与剪贴板细节**：零协议破坏静默抑制递归上传自动建目录的父目录刷新响应；新建/重命名校验非法段名（空 / `.` / `..` / `/` / `\` / `\0`）并支持 `Escape` 取消，画布与抽屉拖拽防护 `__drives__` 及空路径；修复 `term_history` 64 KiB 截断在 UTF-8 / CSI / OSC（含 `ESC` 与 `[` / `]` 边界）处的越界 panic（`8f4cea1`）；重连清空旧隧道并补发 `SetStreamPaused(true)`；避免桌面 `arboard` 双写剪贴板与 Android 假图片同步通知，剪贴板超 20 文件时提示截断数量。
- **LAN 地址解析、登录校验与弹窗收口**：LAN PIN 被拒后同步清除 `saved_devices` 中已保存 PIN；统一严格 `parse_host_port`（支持 IPv6 `[::1]:port` 并校验 `1..=65535` 端口），防止 `--connect-*` 吞掉相邻参数；`sign_in()` 增加防重入与返回取消校验，设置保存校验空设备名与非法服务器地址（如 `https://`）并回写规范化域名；切换标签或自动连接时自动关闭残留 `pin_prompt_modal` 并隔离背景交互。
- **其余体验打磨**：`upload_path` 返回入队状态配合 `SessionTab::closing` 清理暂存文件；为 toast 与复制提示定时器增加代次计数；`on_layout` 忽略 `<1×1` 隐藏帧并重 clamp 平移偏移，重置缩放按钮在存在偏移时也显示；隧道弹窗空地址默认 `127.0.0.1` 并提示无效端口；传输队列保留全部活跃任务并新增取消按钮；移动端文件抽屉适配 `keyboard_height()`。

### 保留观察项（待上游或真机验收）

- **Android 终端 `.send_composing(true)`**：为避免英文/拼音卡字暂保留开启，后续需在真机中文输入法（Gboard/搜狗等）上复测是否泄露预编辑字符。
- **桌面端多按键同时拖拽**：需待 `nsh` 上游在鼠标移动事件中暴露完整按键位掩码后进一步支持。
- **平台实机验证**：Windows `key_grab.rs` 低级钩子与 Linux `linux-gui` GTK 4 界面需通过 GitHub Actions 构建及实机回归确认。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.7-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.7-windows-x86_64.zip` | Windows 10/11 客户端（动态服务运行时切换、低级钩子修复、盘符/覆盖安全传输与完整图标/托盘，含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.7-linux-x86_64.tar.gz` | Linux 客户端（保留 Wayland `restore_token`、浮点滚轮累积、严格 IPv6/端口解析、遮罩焦点隔离与会话常驻挂载，支持 GTK 4.14+ / PipeWire / X11） |
| `relaydesk-app-v0.6.7-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（修复双倍回车、悬浮键多指路由、IME 竞态、文件抽屉键盘避让与剪贴板假通知） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.6

发布 **RelayDesk v0.6.6**（2026-12-26）—— 补齐 **PC 端应用图标与彩色系统托盘图标**，围绕 **NSH v0.11.1** 完成渲染零拷贝、跨平台 PIN 输入、失焦按键释放、异步上传暂存清理、Android 分层返回键、桌面单实例唤醒、窗口位置记忆、静态 `currentColor` 图标与会话常驻挂载等一系列稳定性与交互改进。

### PC 端应用图标、桌面入口与彩色托盘图标

- **补齐 Windows / Linux 应用图标与桌面入口**（`6b1edc5`）：由 `icon.svg` 生成多分辨率 Windows `icon.ico`（16~256，通过 `relaydesk-app.rc` / `embed-resource` 内嵌为 PE 资源 ID `1`，运行时经 `AppOptions::icon` 传入）、Linux `io.relaydesk.app.png`（256×256）及 `io.relaydesk.app.desktop`，发行包同步随包携带。
- **修复桌面端 SVG 系统托盘图标变纯白/纯黑方块**：`nsh-platform-windows` / `nsh-platform-linux` 会将 SVG 托盘图标视为单色模板着色；改为内嵌 `64×64` 彩色 PNG data URI，在深浅色任务栏/面板上保留完整品牌配色。

### 性能、输入安全与跨平台交互修复

- **视频帧 `Arc<BgraFrame>` 零深拷贝传递**（`a88506c`）：`VideoFrameHub` 将待渲染帧由 `Option<BgraFrame>` 改为 `Option<Arc<BgraFrame>>`（锁外包装 `Arc`、`render()` 仅做 O(1) `Arc::clone`），消除每帧持锁深拷贝 8–33 MB 视频帧的开销。
- **替换 Linux GTK 不兼容的 `alert_dialog().input(...)` PIN 弹窗**（`a88506c`）：将连接局域网设备 PIN 与修改本机局域网 PIN 两个弹窗统一替换为跨平台居中模态输入框 `pin_prompt_modal`，支持深浅色/中英文实时切换、空 PIN 校验、点击遮罩/Esc/取消关闭、回车提交及移动端软键盘避让。
- **失焦与切换时自动释放按住的远端键鼠**（`77b669b`）：`DesktopInputState` 同步追踪鼠标五键与已按下键盘键（去重自动连发），在画布 `on_blur`、窗口失焦、切走标签页、进入全屏终端与会话卸载时按 LIFO 幂等释放，防止卡键。
- **异步化移动端文件上传暂存与自动清理**（`77b669b`）：`pick_files` 校验 `PickedStatus`（拦截 `TooLarge` 并弹出中英文提示）；通过 `spawn_blocking` 将字节异步写入 `data_dir()/relaydesk-upload/<pid-nanos-seq>/<safe_name>` 唯一暂存目录防重名覆盖，并在 `TransferFinished` / `Disconnected` / 关闭会话时自动异步清理文件与空子目录。
- **接入 Android 硬件返回键分层回退**（`77b669b`）：在移动端注册 `on_back_press`，按优先级依次关闭设置抽屉、PIN 弹窗、浮层/菜单/分辨率/隧道、文件重命名栏、移动端输入条、文件抽屉、远程终端，再返回设备列表；空设备列表返回 `false` 交由系统退出；同步补齐移动端设置按钮无障碍标签。

### NSH v0.11.1 能力升级与工程卫生

- **桌面窗口位置记忆与单实例唤醒**（`a798a6e`）：主窗口启用 `.restore_bounds(true)` 持久化窗口尺寸与位置（Linux GTK 4 恢复尺寸与模式）；Windows / Linux 启用 `single_instance: true`（不影响 `--host-only` / `--service*` / `--install-*`），并通过 `on_reopen` 与 `next_second_instance()` 唤醒主窗口及转发 `--connect-lan` / `--connect-relay` / `--pin` 参数。
- **静态 `currentColor` SVG 图标**（`a798a6e`）：全部 27 个图标改为编译期静态 `currentColor` SVG（无 root `color` 属性、无字面量色值），通过 `.text_color(...)` 着色复用 SVG 缓存并修复深色模式下固定蓝图标色问题。
- **切换标签与全屏终端时保留会话视图挂载**（`ccbb98d`）：设备列表与已打开会话通过持久化容器 + keyed `each` 常驻挂载，非活动视图以 `display: none` 与 `accessibility_elements_hidden` 隐藏，`Split ↔ Full` 终端切换同样保留 `gpu_view()` 挂载，避免反复重建 GPU 管线与丢失状态；桌面 `key_grab` 由 `effect` 严格同步至当前活动标签。
- **无障碍、国际化、CSPRNG PIN 与 CI 加固**（`a9d521e`）：修复设置抽屉关闭按钮 tooltip 切换语言不刷新的问题；`Switch` / `Checkbox` 补齐 `accessibility_state(Checked)`；移动端悬浮 Dock 与展开按钮无障碍标签接入中英文 i18n；`generate_random_lan_pin` 改用操作系统 CSPRNG（`uuid::Uuid::new_v4()` + 拒绝采样消除取模偏差）；`nsh.json` 补齐 `"svg"` 特性；Linux CI 新增 `cargo check -p relaydesk-app --no-default-features` 无头构建检查；校准 `v0.6.5` 说明中 `#7526` 软件适配器口径与 `#8005` 修复。
- **已知观察项**：Android 12+（API 31+）上 `backdrop_blur` 叠加 `TextureView` 视频画面会触发逐帧 `RenderNode` 重录与模糊，建议后续在真机上压测帧耗时与发热后再决定是否扩大模糊/玻璃材质使用范围。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.6-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.6-windows-x86_64.zip` | Windows 10/11 客户端（内嵌图标与彩色托盘、单实例唤醒、窗口记忆、零深拷贝视频渲染与失焦按键自动释放，含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.6-linux-x86_64.tar.gz` | Linux 客户端（内嵌图标/桌面入口与彩色托盘、修复 PIN 弹窗、单实例唤醒与尺寸记忆、会话常驻挂载，支持 GTK 4.14+ / PipeWire / X11） |
| `relaydesk-app-v0.6.6-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（分层返回键、异步上传暂存清理、会话常驻挂载与无障碍标签国际化） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.5

发布 **RelayDesk v0.6.5** —— 全面修复 **Android 与桌面端（Win10 / Linux）局域网控制、远程终端（PTY）、远程文件传输、锁屏控制与输入交互** 实测问题。

### 底层引擎升级（NSH v0.11.1）与工程稳定性

- **全面升级并精确锁定 NSH v0.11.1**：所有 `nsh-*` 依赖精确锁定为 `=0.11.1`，GitHub Actions（`ci.yml` / `release.yml`）改为直接从 `Cargo.toml` 读取版本号同步拉取对应 `nsh` CLI，彻底杜绝上游小版本发布导致 Android 打包版本失配。
- **充分利用 NSH v0.11.1 性能与稳定性红利**：Windows 端软件适配器下单个 GPU 视图峰值内存提交直降 65%（87.2 MB → 30.1 MB，#7526）；修复 Linux Wayland 托盘+弹出菜单假死（#8005）与 Windows 托盘首次唤醒焦点；修复 Android 8–10 软键盘高度避让与终端滚动列表横竖屏回底；并为 Android 悬浮毛玻璃胶囊 Dock 与悬浮滚轮启用原生 `backdrop_blur` 毛玻璃渲染（API 31+）。

### 远程终端（PTY）全链路修复

- **Win10 被控端 ConPTY 标准句柄修复**：按微软官方 ConPTY 规范移除 `STARTUPINFOEXW` 中误传的 `STARTF_USESTDHANDLES` + `NULL` 句柄设置，并将 PowerShell UTF-8 初始化逻辑整体包裹在 `try/catch` 内，解决 Win10 被控端终端无法启动或无输出的问题。
- **修复浅色模式下终端“黑底黑字”与首包丢失**：为 `nsh_base::terminal()` 显式指定高对比度暗色调色板（`#e2e8f0` / `#0b0f17`）；新增 64 KiB 按行裁剪历史回放缓冲与挂载后去重回放机制，修复局域网低延迟首包丢失、关闭重开空白及断线重连后终端假死问题。
- **Android 移动端终端交互增强**：挂载后自动聚焦唤起软键盘（消除与远控 IME 关闭的竞态），开启 `.send_composing(true)` 避免英文/拼音卡字，并在底部快捷栏最前方新增 **键盘**（手动唤起软键盘）与 **↵**（回车并清理输入法缓冲）按钮，且点击快捷栏按钮不再收起软键盘。

### Android 控制端深度修复与精简

- **蓝点光标防抖与 1:1 等比精准追踪**：移动端由本地手势状态机独占蓝点坐标，避免 Win10 延迟回传的 `CursorPos` 造成回弹抖动；改用稳定 `page` 坐标与真实视频渲染视口尺寸 `(vp.w, vp.h)` 计算等比灵敏度，锁定主指 ID、退出防抖重锚并加入低速精调曲线与 `0.35dp` 微抖死区。
- **实时输入法升级为 3 行哨兵网格**：通过 `set_selection + insert_text` 直接重写原生 `EditText`，彻底修复 Android 退格删除变成“重复粘贴”且无法删除的问题；结合延迟 `on_selection_change` 检测，原生支持 Android 软键盘自带的 **Left / Right / Up / Down** 方向键（可与 `Shift/Ctrl/Alt` 修饰键组合）。
- **顶部快捷键栏修复防退出 & 按清单精简**：为顶部快捷键条加上 `KeyboardTaps::Always` 与 `.focusable(false)`，彻底修复输入中点击 `Ctrl / Alt / Shift` 导致收起键盘并退出输入模式的问题；按钮精简为 `Ctrl`、`Alt`、`Shift`、`Win`、`Esc`、`Tab`、`Home`、`End`、`PageUp`、`PageDown`、`Ctrl+A`、`Ctrl+C`、`Ctrl+V`、`Fn`（点击 `Fn` 展开/收起 `F1`–`F12` 功能键行，修饰键组合后自动释放）。
- **移除 Android 端 TCP 隧道入口**：清理移动端「更多操作」中的本地 TCP 端口转发入口，仅在桌面端保留。

### 远程文件传输与桌面端（Win10 / Linux）体验修复

- **TCP 分帧取消安全修复（解决下载报错 `unknown frame`）**：将 `FrameReceiver::Tcp` 升级为带持久化 `BytesMut` 缓冲的 `read_buf` 取消安全分帧器，彻底解决局域网直连下载/上传 64 KiB 大文件分片时在 `tokio::select!` 下帧错位断开的问题（全平台受益）。
- **Android 16 下载目录权限回退与远程文件删除/重命名修复**：Android 端自动探测目录真实可写权限，规避 Scoped Storage 权限拒绝并弹出保存路径提示；删除文件/目录支持自动清除 Windows 只读属性重试，不再以冗余 `list_files` 覆盖错误提示；移动端文件项改为两行卡片防止“删除”按钮被长文件名挤出；**重命名改为全平台统一内联输入框**，修复 Linux GTK 控制端弹窗缺少文本框导致重命名失效的问题。
- **修复全端鼠标滚轮 120× 重复放大**：按协议逻辑滚轮格数归一化 Win10 / Linux 控制端滚轮、触控板与 Android 虚拟滚轮/三指滚动，并在 Linux Wayland 端钳位步进范围，解决滚一格飞几十页的问题。
- **Win10 锁屏控制 & Linux Wayland 锁屏提示**：Win10 被控端改用独立无窗口 Win32 线程 `DedicatedWinInputWorker` 每次注入前切换至活动输入桌面（`Default` / `Winlogon`），安装运行系统服务后即可直接点击解锁 Win10 锁屏与 UAC；非服务权限或 Wayland 锁屏拒绝键鼠时向控制端推送明确引导提示。
- **桌面端光标、焦点、系统键钩子与 1:1 边缘平移**：Win10 “拦截系统键”钩子改为严格限定仅在 RelayDesk 为系统前台窗口且位于远程标签页时生效，切去本地软件不再全局劫持；远端提供硬件光标贴图时隐藏本地重复指针并以 0 延迟跟随本地鼠标消除双影；进入会话自动聚焦画布且工具栏按钮不再抢焦点；「原始 1:1」模式支持鼠标近边平滑自动平移超宽/超高远端桌面。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.5-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.5-windows-x86_64.zip` | Windows 10/11 客户端（修复 ConPTY 终端、独立线程锁屏输入、取消安全文件传输、滚轮倍率与前台系统键拦截，含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.5-linux-x86_64.tar.gz` | Linux 客户端（修复文件内联重命名、滚轮倍率、单光标零延迟、1:1 边缘平移与 Wayland 锁屏提示，支持 GTK 4.14+ / PipeWire / X11） |
| `relaydesk-app-v0.6.5-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（修复蓝点光标防抖、实时 IME 删除/方向键、快捷键栏防退出与 `Fn` F1–F12、全屏 PTY 终端及远程文件下载/删除） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.4

发布 **RelayDesk v0.6.4** —— 原生支持 **`wstunnel` 风格 TLS SNI 伪装、服务端证书 SHA-256 指纹固定（Pinning）与自签证书裸跑 443 模式**，并统一客户端 REST/WSS 底层传输栈。

### 新增功能与网络穿透增强

- **客户端 TLS SNI 伪装 + 证书 SHA-256 指纹固定 / 跳过校验（Windows / Linux / Android 全端生效）**：
  - 在登录页与设置抽屉的折叠区「高级网络选项（代理 / TLS SNI 伪装）」中新增：
    - **TLS SNI 伪装域名**（如 `www.microsoft.com`），支持 TCP 直连 `vps_ip:443` 同时在 TLS ClientHello 中发送伪装 SNI；
    - **服务端证书 SHA-256 指纹固定（推荐，防中间人）**：支持 64 位十六进制或带冒号格式，校验精确证书指纹并保持完整 TLS 签名验证；
    - **跳过 TLS 证书校验**：适配自签证书或 SNI 伪装快捷接入（填了指纹时指纹校验优先生效，未配置时默认仍走严格 `webpki_roots` 公网 CA 校验）。
  - 统一 `RelayApiClient`（REST 登录/设备/会话）与 WebSocket 通道共享同一套 `tokio-rustls` 连接器（TCP / HTTP `CONNECT` 代理 / 自定义 SNI / 证书校验），并从 `relaydesk-core` 移除 `ureq` 依赖，进一步精简客户端体积。
- **服务端可选内置原生 TLS（免域名、免 Caddy 裸跑 443）**：
  - `relaydesk-server serve` 新增 `--tls-self-signed`（`RELAYDESK_TLS_SELF_SIGNED`）与 `--tls-cert` / `--tls-key`（`RELAYDESK_TLS_CERT` / `RELAYDESK_TLS_KEY`）。
  - 开启 `--tls-self-signed` 时使用纯 Rust `rcgen` 自动生成 ECDSA P-256 自签证书并持久化在 SQLite `meta` 表（重启后指纹不变），启动日志自动打印 `Client TLS Cert SHA-256 Pin`，且基于 `with_single_cert` 天然接受任意伪装 SNI（如 `www.microsoft.com`）；同时完全保留无参数运行在 Caddy/Nginx 后的常规部署方式。
- **端到端集成测试加固**：
  - 新增 `e2e_tls_sni_override_with_cert_pinning_and_skip_verify` 与自签证书持久化单测，端到端验证严格模式拦截、错误指纹拦截、正确指纹 + `SNI = www.microsoft.com` 全链路 H.264/WSS 传输及跳过校验模式。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.4-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、支持 `--tls-self-signed` 任意 SNI 裸跑 443、零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.4-windows-x86_64.zip` | Windows 10/11 客户端（支持 TLS SNI 伪装与证书指纹固定、便携 `config.json`、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.4-linux-x86_64.tar.gz` | Linux 客户端（NSH GTK 4.14+ + `wgpu`、支持 TLS SNI 伪装与证书指纹固定、Wayland PipeWire / X11、远程终端与 TCP 隧道） |
| `relaydesk-app-v0.6.4-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（支持 TLS SNI 伪装与证书指纹固定、静态 C++ 运行时、16 KB 页对齐、鼠标模式、双态实时 IME、全屏终端快捷条） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.3

发布 **RelayDesk v0.6.3** —— 为 VPS 中继服务端内置 **单文件零依赖 `/admin` Web 管理控制台**，补齐管理员在线建号、实时凭证吊销、在线设备强制下线与登录防爆破限流。

### 服务端新增功能与安全加固

- **内置 `/admin` Web 管理控制台（零前端构建链、单静态二进制）**：
  - 通过 `include_str!` 直接内嵌原生 HTML/CSS/JS 管理界面（支持中文 / English 与深浅色自动切换，纯 `textContent` 防 XSS，附带 `Cache-Control: no-store` 与 `X-Frame-Options: DENY` 安全响应头）。
  - **首次部署零门槛引导**：空数据库首次访问 `/admin` 时展示一次性「创建首个管理员账号」表单（SQLite `BEGIN IMMEDIATE` 原子写入，完成后永久锁定）。
  - **用户与在线设备管理**：支持顶部状态概览（总用户数、在线设备、活跃中继通道、已禁用账号）、管理员直接新建用户（含随机密码生成）、重置密码、设/撤管理员、启用/禁用与删除账号，以及查看所有在线设备并一键强制下线；普通用户登录 `/admin` 仅可自助修改个人密码。
- **即时凭证吊销与活体断开**：
  - SQLite `users` 表新增 `is_admin`、`disabled`、`token_version` 字段，启动时自动无损迁移旧版 3 列数据库。
  - 重置密码、禁用、降权或删除用户时立即递增 `token_version` 使旧 JWT 失效，并主动断开该用户全部在线 `/ws/agent` 连接；事务层严格禁止禁用、降权或删除最后一个活跃管理员。
- **登录防爆破限流与完整 CLI 兜底**：
  - `/api/login` 新增基于 `X-Real-IP` / `X-Forwarded-For` 的内存滑动窗口失败限流（触发返回 `429`）。
  - 保留并扩展 CLI 管理命令（`user add --admin` / `passwd` / `set-admin` / `enable` / `disable` / `delete` / `list`），支持 `serve --no-admin-ui`（或环境变量 `RELAYDESK_NO_ADMIN_UI=1`）完全关闭 Web 管理入口。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-server-v0.6.3-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（内置 `/admin` WebUI、零 glibc 依赖、IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `relaydesk-app-v0.6.3-windows-x86_64.zip` | Windows 10/11 客户端（NSH Win32/Direct2D + `wgpu`、便携 `config.json`、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.3-linux-x86_64.tar.gz` | Linux 客户端（NSH GTK 4.14+ + `wgpu`、Wayland PipeWire / X11、便携 `config.json`、远程终端与 TCP 隧道） |
| `relaydesk-app-v0.6.3-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（静态 C++ 运行时、16 KB 页对齐、鼠标模式、双态实时 IME、全屏终端快捷条） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.2

发布 **RelayDesk v0.6.2** —— 深度重构 **Android 鼠标模式与双态输入体验**，并全面优化 **Windows / Linux 桌面端上手流程、远端工具栏与全端字体粗细一致性**。

### Android 控制端交互与 UI 重构

- **类 RustDesk 鼠标模式手势引擎与软件光点**：
  - 统一采用相对位移「鼠标模式」：单指滑动移动光标（缩放自适应灵敏度、绝不瞬移）、单指轻触左键、单指长按 / 双指轻触右键、双击并拖动左键框选与拖窗、双指缩放与平移画布、三指垂直滑动滚轮，并在远端画布实时绘制柔和圆点光标指示。
  - 提供右侧紧凑悬浮滚轮胶囊（`∧` / `≡` / `∨`，长按连续滚动、点中间中键、上下拖拽调位，横屏自动居中夹紧不裁切）及可选底部悬浮 `L / R` 键（默认隐藏以免遮挡远端 Windows 任务栏，可在鼠标模式卡片中按需开启）。
- **激活输入 / 未激活输入双态实时直输**：
  - 未激活输入时底部展示 RelayDesk 悬浮暗色毛玻璃胶囊 Dock（`激活输入` / `鼠标模式设置` / `远程终端` / `远端文件` / `更多操作` / `收起`），`断开连接` 移入 `更多操作` 防误触；`鼠标模式设置` 与 `更多操作` 改为悬浮圆角卡片，打开不引起远端视频画布缩放抖动。
  - 点击 `激活输入` 自动弹出手机系统输入法并实时直输远端（支持中文拼音组合输入、逐字退格、虚拟修饰键 `Ctrl/Alt/Shift/Win` 组合与剪贴板粘贴），顶部显示单行可横滑快捷键条（横屏最多展开 1 行 `Fn` 或扩展键）与可点击重新唤起键盘的状态徽章；系统收起键盘时自动退回未激活状态。
- **Android 16 全面屏安全区与移动端全屏终端**：
  - 为登录页、设备列表、设置抽屉、远端文件、重连/提示横幅、Toast 与连接/分辨率/隧道弹窗全面补齐 Safe-Area 适配与窄屏自适应宽度。
  - 移动端远程终端（PTY）默认全屏（隐藏桌面端分屏按钮与悬浮 Dock），并在软键盘上方新增单行横滑终端快捷按键条（`Esc`、`Tab`、`Ctrl+C`、`Ctrl+D`、`Ctrl+L`、`↑↓←→`、`|`、`/`、`~`、`粘贴`）。

### PC 端（Win10+ / Linux）上手体验与排版精修

- **全端统一 2 档字重规范（解决中英文字体粗细不一致）**：
  - 针对 Windows 10 `Microsoft YaHei UI` 与常见 Linux 中文字体缺少 `500 (Medium)` / `600 (Semibold)` 原生字重导致的 DirectWrite/Pango 跨档跳变，全项目统一收口为 `400 (Normal)` + `700 (Bold)` 两档字重，并修复输入框与按钮在运行中切换深浅色主题时的悬停/聚焦色残留。
- **零门槛首次上手与本机卡片内联 PIN 管理**：
  - 取消首次启动的强制中继登录墙，打开直接进入设备列表并自动扫描局域网，顶部提供一键「登录中继服务器」入口。
  - 首页本机卡片直接集成局域网地址复制与 **访问 PIN 内联管理**（一键生成 6 位 PIN、显示/隐藏、一键复制、弹窗修改与更换）；局域网模式下首次开启「允许远程控制」且未设 PIN 时自动生成可用 6 位 PIN。
  - 点击局域网列表中需 PIN 的设备直接弹出系统原生 PIN 输入框，输入回车即连；设置抽屉新增底部固定「保存并应用」状态栏，避免修改设备名/PIN 漏保存。
- **精简桌面端远端控制工具栏**：
  - 重构为「图标 + 短文案」紧凑单行布局（默认窗口与 125%/150% 高分屏均不折行），将分辨率、画质预设（自动/流畅/均衡/高清）、缩放比例（适应窗口/1:1）与刷新关键帧整合进统一的「显示」浮层。
  - 收起工具栏改为顶部水平居中悬浮拉条，不再遮挡远端窗口或浏览器左上角标签页。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.6.2-windows-x86_64.zip` | Windows 10/11 客户端（NSH Win32/Direct2D + `wgpu`、便携 `config.json`、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.2-linux-x86_64.tar.gz` | Linux 客户端（NSH GTK 4.14+ + `wgpu`、Wayland PipeWire / X11、便携 `config.json`、远程终端与 TCP 隧道） |
| `relaydesk-app-v0.6.2-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（静态 C++ 运行时、16 KB 页对齐、鼠标模式、双态实时 IME、全屏终端快捷条） |
| `relaydesk-server-v0.6.2-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.1

发布 **RelayDesk v0.6.1** —— 紧急修复 **Android（含 Android 16）安装后启动闪退**，以及 **全平台点击连接时的会话生命周期崩溃** 问题。

### 问题修复

- **修复 Android 安装后启动即闪退（`UnsatisfiedLinkError: libc++_shared.so not found`）**：
  - OpenH264 在 Android NDK 编译时默认链接动态 `libc++_shared.so`，而 `nsh package` 仅打包单库 `libnsh.so` 导致系统加载失败。
  - 通过 `.cargo/config.toml`（`CXXSTDLIB_*=c++_static`）与 `relaydesk-core/build.rs`（链接 `c++abi`）将 C++ 运行时静态链接进 `libnsh.so`，最终产物仅依赖 Android 系统基础库（`libc/libm/libdl/liblog/libandroid/libjnigraphics`），且所有 `PT_LOAD` 段保持 `0x4000`（16 KB）对齐，兼容 Android 15/16 设备。
  - Android / iOS 默认配置路径直接使用应用私有数据目录，不再探测只读系统目录。
- **修复点击“连接”时的 Tokio 运行时与 NSH 信号生命周期崩溃（Android / Windows / Linux）**：
  - 新增 `ViewerSession::prepare_managed`，在 `nsh_core::spawn` 的 Tokio 上下文内再启动会话网络与解码任务，避免在同步点击事件回调中调用 `tokio::spawn` 引发无运行时 Panic。
  - 在 `AppState` 持有根级 `app_owner`，将 `SessionTab` 信号、会话事件循环、登录/扫描/刷新与文件重命名/删除弹窗异步任务统一托管至根级作用域，彻底解决切换页面或折叠局域网直连栏销毁临时 Owner 导致的信号访问 Panic。

### 工程与质量加固

- **CI / Release 增加 Android APK ELF 自动校验门禁**：每次构建自动检查 `libnsh.so` 的 `DT_NEEDED`（禁止未打包动态库）、`PT_LOAD` 16 KB 页对齐及 JNI 入口符号（`JNI_OnLoad` / `Java_com_longbridge_nsh_Native_runRust`）。
- **新增移动端直连无头回归测试**：在 `relaydesk-ui` 测试中覆盖 Android 模式下展开局域网直连并点击立即连接的完整链路。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.6.1-windows-x86_64.zip` | Windows 10/11 客户端（NSH Win32/Direct2D + `wgpu`、便携 `config.json`、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.1-linux-x86_64.tar.gz` | Linux 客户端（NSH GTK 4.14+ + `wgpu`、Wayland PipeWire / X11、便携 `config.json`、远程终端与 TCP 隧道） |
| `relaydesk-app-v0.6.1-android-arm64-v8a.apk` | Android 8.0–16 ARMv8（`arm64-v8a`）纯控制端安装包（静态 C++ 运行时、16 KB 页对齐、触控/触控板手势、手机端 IME、终端与文件传输） |
| `relaydesk-server-v0.6.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.6.0

发布 **RelayDesk v0.6.0** —— 全面迁移至纯 Rust 原生跨平台 GUI 架构 **Native Shell (`nsh 0.11`)**，彻底移除 `gpui-kit` 依赖，并首次推出 **Android ARMv8 (`arm64-v8a`) 纯控制端 APK**。

### 重大变更与新功能

- **全面迁移至纯 Rust `nsh` 原生 GUI（彻底移除 `gpui-kit`）**：
  - 统一重构桌面端与移动端 UI 至 `crates/relaydesk-ui`，基于操作系统原生组件渲染（Windows 原生 Win32 / Direct2D / DirectWrite、Linux 原生 GTK 4 / Pango、Android 原生 View / StaticLayout），无 QuickJS / WebView 运行时开销。
  - 远端视频画布改用 `nsh-gpu` (`wgpu`) 零回读纹理上传并在 WGSL 着色器中直接合成软件光标，跨 D3D12 / Vulkan / GLES 一致且按需唤醒渲染。
  - 远端原生终端（PTY）切换为 `nsh_base::terminal()`，完整支持 ANSI 配色、选区复制、原生中文 IME，且分屏与全屏模式切换不卸载、不丢终端输出缓冲。
  - 远端文件重命名与删除确认接入原生系统 `AlertDialog` 弹窗，深浅色主题同步系统标题栏与 Android 状态栏外观，图标全部改为内联 SVG（彻底消除缺失图标问题）。
- **新增 Android ARMv8（`arm64-v8a`）纯控制端 APK**：
  - Android 严格限定为**仅控制端**，通过 `relaydesk-core` `host` Cargo 特性在编译期完全剥离全部被控端抓屏、输入注入、PTY Host、Windows 服务/虚拟显示器与 `image` 等无关代码，不渲染任何被控端开关与配置。
  - 针对触屏操控深度适配：支持**直触 / 触控板**双模式切换、长按右键、双指捏合缩放平移与双指滚轮滚动、可折叠虚拟快捷键栏（`Ctrl` / `Alt` / `Shift` / `Win` / 方向键 / `Alt+Tab` / `CAD`）、文件上传下载、远端原生终端与 TCP 隧道。
- **双端输入法策略与全按键鼠标拖拽**：
  - **PC 端使用远端输入法**：桌面端画布透传底层物理扫描码（即使本机 Windows/Linux 开启本地中文输入法产生 `VK_PROCESSKEY` 也不再吞键），直接由远端系统输入法处理；点击画布自动聚焦。
  - **移动端使用控制端输入法**：Android 端提供专属 `IME` 输入条（自动聚焦、`Send` 发送键、连续输入不收起键盘、附带 `⌫`/`↵` 与剪贴板发送，关闭时自动收起软键盘），直接通过 `TextInput` 将手机端输入法上屏文本发送至远端。
  - **桌面端全按键长按拖拽**：完整支持鼠标左键、右键、中键及侧键（Back/Forward）的按下/持续拖拽/松开与原地点击，消除右键重复释放与重复点击问题。

### 性能与工程精简优化

- **细粒度响应式渲染**：拆分外层粗粒度重绘，`gpu_view()` 视频画布与 `terminal()` 在会话期内仅挂载一次，不再因每秒 FPS/RTT 刷新、Toast 提示或抽屉/浮层开关重建；搜索/登录/隧道/新建目录输入框保持静态挂载不丢焦点。
- **桌面端微交互打磨**：为按钮、图标、标签页、列表行与浮层补充手型光标、悬停高亮、输入框聚焦高亮、中英文悬浮提示（Tooltip）与卡片/浮层阴影层级。
- **依赖大幅瘦身**：将 REST 客户端与测试从 `reqwest` 切换为复用 `nsh` 自带的 `ureq 3`（移除整条 `reqwest` / `tower-http` / `h2` 依赖栈），收紧 `tokio` 为按需特性，显著降低编译耗时与产物大小。
- **GitHub Actions 三端发布流水线**：新增 `build-android` 任务通过 `native-shell/setup-nsh` 自动构建并发布 `arm64-v8a` APK；Linux 构建切换为 GTK 4 + PipeWire，Windows 继续内置 `usbmmidd_v2` 虚拟显示器驱动。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.6.0-windows-x86_64.zip` | Windows 10/11 客户端（NSH Win32/Direct2D + `wgpu`、便携 `config.json`、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.6.0-linux-x86_64.tar.gz` | Linux 客户端（NSH GTK 4.14+ + `wgpu`、Wayland PipeWire / X11、便携 `config.json`、远程终端与 TCP 隧道） |
| `relaydesk-app-v0.6.0-android-arm64-v8a.apk` | Android 8.0+ ARMv8（`arm64-v8a`）纯控制端安装包（NSH 原生界面 + `wgpu`、触控/触控板手势、手机端 IME、终端与文件传输） |
| `relaydesk-server-v0.6.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.5.1

发布 **RelayDesk v0.5.1** —— 重点修复 **Windows 10 → Windows 10 远程原生终端（PTY）不可用** 与 **工具栏发送系统快捷键无响应** 问题，并将默认配置路径升级为 **Portable 便携模式（可执行文件同目录 `config.json`）**。

### 新功能与改进

- **默认 Portable 便携配置路径**：
  - GUI 与 `--host-only` 默认优先读写 **`<可执行文件所在目录>/config.json`**（`--config <路径>` 仍具最高优先级），方便免安装绿色拷贝与 U 盘/多目录独立配置。
  - 当程序位于 `Program Files`、`Windows`、`/usr/bin` 等只读/系统受保护目录时自动安全回退至系统配置目录（`%APPDATA%\relaydesk\config.json` 或 `~/.config/relaydesk/config.json`）。
  - Windows 后台服务（`RelayDeskService`）在便携目录安装时与 GUI 共享同一份 `<exe_dir>\config.json`，并通过 IPC 回传实际生效路径。

### 修复与优化

- **彻底修复 Windows 10 → Windows 10 远程 PTY 终端无法使用**：
  - **被控端改用原生 Win32 ConPTY**：替换会向 Win10 系统 `kernel32.dll` 传递不兼容标志（`0x7` → `E_INVALIDARG`）并导致光标查询阻塞的 `portable-pty 0.9` Windows 路径，直接使用 `CreatePseudoConsole(..., dwFlags = 0)`；移除会闪黑框和阻塞的 `powershell -Version` 探测，按 `pwsh.exe → powershell.exe → cmd.exe` 自动启动并初始化 UTF-8（中文正常显示），优化子进程退出码检测与无死锁回收。
  - **控端终端渲染、IME 与按键补齐**：为 `vt100` 补充 `ESC[6n`/`ESC[5n`/`ESC[c`/`ESC[>c` 终端查询自动应答；改为按无内边距内容区动态计算行列数（彻底解决 310px 分屏裁切底部光标与提示符的问题）并对齐 Windows 输入法（IME）候选框坐标；补齐 `Alt+<key>`、`F1–F12`、`Ctrl+方向键`、`Shift+Insert` 粘贴、重连恢复与事件冒泡拦截。
- **彻底修复 Windows 10 工具栏「发送快捷键」与系统键捕获无响应**：
  - 针对 Win10 拦截或丢弃合成 `SendInput` 的系统快捷键提供原生执行通道：`Win+L` 走原生 `LockWorkStation`（支持 `LocalSystem` 服务向当前控制台用户会话锁屏）；`Alt+Tab` / `Win+D` / `Win+E` / `Win+R` 走官方 Explorer Shell CLSID（绕过 UIPI 权限隔离）；`Ctrl+Shift+Esc` 直接拉起任务管理器；其余组合键改用新增原子 `SendKeyCombo` 批量注入并自动清理残留修饰键、补齐 IBM Set-1 扫描码（修正 `PrintScreen` 与左右修饰键）。
  - 未安装 Windows 后台服务时点击 `Ctrl+Alt+Del` 不再静默无反应，通过 `HostNotice` 在界面给出明确提示。
  - 修复点击「捕获 Win / Alt+Tab」开关抢占画布焦点导致 `WH_KEYBOARD_LL` 钩子未激活，以及提前松开修饰键导致 `Tab`/`Esc` 卡键的问题。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.5.1-windows-x86_64.zip` | Windows 10/11 客户端（便携 `config.json`、修复 Win10 ConPTY 与系统快捷键、含 `usbmmidd_v2` 虚拟显示器驱动与 Windows 服务） |
| `relaydesk-app-v0.5.1-linux-x86_64.tar.gz` | Linux 客户端（便携 `config.json`、Wayland + PipeWire / X11 XRandR、远程终端/TCP 隧道、完整图标包） |
| `relaydesk-server-v0.5.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.5.0

发布 **RelayDesk v0.5.0** —— 重磅新增 **Windows 虚拟显示器（无头主机 / 2K 支持）**、**被控端黑屏防偷窥（不锁屏）**、**远程分辨率切换与 2K HiDPI 修复**、**文件传输增强（文件夹递归 / 拖拽上传 / 冲突策略 / 重命名）**，以及**原生远程终端（PTY）与 TCP 端口转发隧道**，同时彻底修复多处 UI 图标缺失问题。

### 新功能

- **Windows 虚拟显示器（无头主机 / 2K / 4K 完整支持）**：
  - 集成 Microsoft WHQL 签名的 Amyuni `usbmmidd_v2` 虚拟显示器驱动（Windows 发行包内置，免测试签名），支持在「设置 → Windows 虚拟显示器」中一键 UAC 安装/卸载驱动、手动添加/移除虚拟屏及状态检查（亦提供 `--install-vdd` / `--uninstall-vdd` CLI 参数）。
  - 支持「无头主机连接时自动插入虚拟屏」开关：当无物理显示器且已安装驱动时，远程连接自动插入虚拟屏并启用零拷贝 DXGI 硬件采集，解锁 1080P / 2K / 4K 分辨率，会话结束后自动拔出。
- **被控端黑屏防偷窥（不锁屏）**：
  - 在「设置 → 本机与访问安全」新增「被控时黑屏防偷窥（不锁屏）」开关，有远程连接时自动隐藏被控端物理显示器画面、断开后立即恢复。
  - **Windows（Win10 2004+ / Win11）**：基于原生 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 创建点击穿透纯黑置顶窗口，现场物理屏纯黑，DXGI/GDI 采集完全穿透、远程控制不受影响（零 DLL 注入）。
  - **Linux X11**：通过 XRandR 将活跃 CRTC Gamma 置零（不影响帧缓冲采集），会话结束自动恢复原 Gamma 曲线。
- **远程原生终端（PTY）与 TCP 端口转发隧道**：
  - 远程工具栏新增「终端」入口：主机端基于 `portable-pty`（Windows ConPTY / Linux openpty）启动原生登录 Shell，客户端基于 `vt100` 解析 ANSI / 256 色 / 真彩色与实时光标，支持 `Ctrl+C/D/L`、方向键、滚轮回看与粘贴/复制，并可一键切换「全屏终端」（自动暂停视频流节省带宽与 CPU）。
  - 远程工具栏新增「隧道」入口：复用现有控制通道（LAN 直连与 WSS 中继通用）实现多路本地 TCP 端口转发（`127.0.0.1:<本地端口> → <远端主机>:<远端端口>`），实时展示活跃连接数与上下行流量，断开自动清理监听。
- **远程分辨率切换与无头自动适配**：
  - 远程工具栏新增分辨率选择器（显示当前 `宽×高`），支持一键「适配本机屏幕」、选择任意远端支持模式或恢复初始分辨率；Windows 主机在无头模式下会自动通过 `EDS_RAWMODE` + `CDS_TEST` 探测驱动可用模式，Linux X11 同步支持 XRandR 动态切换。
  - 当 1080P / 2K / 4K 控端连接处于小分辨率（`≤ 1280×800`）的无头主机时，自动切换至最贴合本机比例的高分辨率，若显卡驱动无更高模式则在界面给出虚拟显示器指引。
- **文件传输实用能力补齐**：
  - 支持外部文件与文件夹直接**拖拽上传**至远程桌面画布或文件管理抽屉。
  - 支持**文件夹递归上传与递归下载**（安全过滤相对路径 `..` 穿越，并发队列流式传输不阻塞键鼠操控）。
  - 新增同名冲突策略切换（**重命名 / 覆盖 / 跳过**）、远程文件/目录**行内重命名**以及自定义本地下载保存目录。

### 修复与优化

- **修复 Tab 右上角关闭 `×`、红色断开按钮及 29 处 UI 图标不显示**：新增按需打包的 `RelayDeskAssets`（组合 `icon_assets!` 与组件默认图标包），并增加自动源码扫描回归测试确保全部 55 个 UI 图标可靠加载。
- **修复 Windows 2K/4K 高分屏模糊与 GDI 虚拟化缩放问题**：在 GUI、`--host-only` 与后台服务进程启动时启用 `Per-Monitor V2` DPI 感知，自适应屏幕初始窗口尺寸，并修正 `1:1` 缩放模式在 HiDPI 下的物理像素换算。
- **修复会话断开/重连时剪贴板线程阻塞**：优化 `ClipboardWorker` 清理流程，释放时不再阻塞 Tokio 异步线程等待系统剪贴板响应，显著提升主机重启与网络波动时的重连速度。
- **协议精简**：将分辨率列表与无头状态直接合入 `ControlMsg::DisplayList`，并将局域网发现 `pin_configured` 简化为布尔值，移除早期过渡兼容层与额外往返延迟。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.5.0-windows-x86_64.zip` | Windows 10/11 客户端（含 `usbmmidd_v2` 虚拟显示器驱动、黑屏防偷窥、远程终端/TCP 隧道、Per-Monitor V2 HiDPI、Windows 服务） |
| `relaydesk-app-v0.5.0-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire / X11 XRandR、X11 黑屏防偷窥、远程终端/TCP 隧道、完整图标包） |
| `relaydesk-server-v0.5.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.4.2

发布 **RelayDesk v0.4.2** —— 修复**无物理显示器（Headless）Windows 10 被控黑屏**、**局域网直连 PIN 握手报错与交互体验**、**Media Foundation / VA-API 硬件编解码运行时回退**，以及 **Linux 被控端（Wayland Tokio 嵌套阻塞修复 + 纯 Rust X11 / Xvfb 支持）** 的跨系统稳定性问题。

### 修复与优化

- **无物理显示器（Headless）Windows 10 原生支持与 DXGI 首帧黑屏过滤**：
  - 被控会话启动时自动调用 `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` 与非阻塞显示唤醒消息，防止熄屏休眠导致画面中断。
  - 新增 **Win32 GDI `BitBlt` 自动兜底**：当无显示器或休眠导致 DXGI `DuplicateOutput` 不可用，或 `AcquireNextFrame` 启动后 `250ms` 内无真实桌面帧时，自动切换至 GDI 抓屏（含实时光标合成与静止帧字节去重），并在 DXGI 恢复推帧后无缝切回零拷贝 DXGI。
  - 过滤 DXGI `LastPresentTime == 0 && AccumulatedFrames == 0` 的未写入首帧，避免静止桌面缓存全黑画面。
- **局域网直连握手应答与更友好的 PIN 交互**：
  - 新增 `DirectHandshakeReply` / `DirectRejectReason` 握手响应，明确区分「被控端未设置 PIN」「PIN 码错误」「协议版本不兼容」，彻底消除原先被拒时的 `tcp read header failed` / `control send failed` 误导报错，并在鉴权失败后停止无意义的自动重连。
  - 局域网发现广播（`LanBeacon::Pong`）新增向后兼容的 `pin_configured` 状态，扫描列表直接显示 `未设 PIN` / `需 PIN` / `已保存 PIN` 徽章；点击「连接」时自动展开并预填 `IP:端口`、聚焦 PIN 输入框（回车即连，连接成功后自动记住），鉴权失败返回设备列表时自动清理错误 PIN 方便重输。
  - 本机开启「允许远程控制」但尚未配置 PIN 时，顶部状态卡片直接提供「未设局域网 PIN · 点此设置」快捷按钮。
- **Windows Media Foundation 与全平台硬件编解码运行时自动回退**：
  - 修复 Windows Media Foundation 异步硬件编码器（Intel QSV / NVENC / AMD AMF）因丢弃连续 `METransformNeedInput` 事件导致的管线死锁，并为 `IMFDXGIDeviceManager` 共享设备开启 D3D11 多线程保护。
  - 修复 Windows Media Foundation DXVA 硬件解码器直接 CPU `Lock` GPU 纹理失败或返回空长度问题，优先通过 `IMFDXGIBuffer` 拷贝至 `Staging` 纹理或 `IMF2DBuffer::Lock2D` 读取，并遵循 `MF_MT_MINIMUM_DISPLAY_APERTURE` 裁剪显示尺寸。
  - 在 `Auto` 模式下为全平台（Windows MF / Linux VA-API）新增**运行时编码/解码失败与静默吞帧（如 VA-API DPB 重排缓冲导致静止桌面首帧黑屏）自动回退 OpenH264**，并立即重放缓存 IDR 帧出图，同时同步更新「连接详情」中的解码后端显示。
- **Linux 跨系统被控修复与纯 Rust X11 / Xvfb 后端**：
  - 修复 Linux Wayland 被控端在 Tokio 异步上下文中调用 `rt.block_on` 导致的建连与键鼠注入 Panic，改用 `spawn_blocking` 初始化与有序异步 D-Bus 注入队列；修复 PipeWire 帧读取忽略 `chunk.offset()` 及默认 feature 下的编译问题。
  - 新增纯 Rust（基于 `x11rb`，零额外 C 依赖）的 **X11 被控端后端**（支持 RandR 多屏、XFixes 光标、XTest 键鼠与中文剪贴板粘贴），在 Xorg 桌面及无头 `Xvfb` 服务器上自动启用，并在 Wayland Portal 不可用时无缝回退。
  - 修复文件管理面板在 Linux 根目录 `/` 下新建文件夹的路径拼接问题。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.4.2-windows-x86_64.zip` | Windows 10/11 客户端（支持无显示器 GDI 自动兜底、MF 硬编硬解修复与自动回退、直连 PIN 引导、Windows 服务） |
| `relaydesk-app-v0.4.2-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire 与纯 Rust X11/Xvfb 双后端、VA-API 硬解静默回退、直连 PIN 引导） |
| `relaydesk-server-v0.4.2-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.4.1

发布 **RelayDesk v0.4.1** —— 修复多网卡（尤其是安装 WSL / Hyper-V / Docker / 虚拟机后的 Windows 10/11）环境下的**局域网自动发现失败**与**本机局域网地址排序**问题，并优化局域网直连探测速度。

### 修复与优化

- **修复 Windows 多网卡局域网发现失效问题**：
  - 扫描端改为枚举全部活跃 IPv4 网卡并**逐网卡绑定源 IP**，同时向子网定向广播（如 `192.168.1.255:21120`）、受限广播与 IPv4 组播（`239.255.42.99:21120`）发送探测包，并在 1.2s 内分 3 轮重发，彻底解决 `vEthernet (WSL)` 等低跃点虚拟网卡劫持广播及 Wi-Fi 偶发丢包问题。
  - 被控端发现响应器同步在各活跃 IPv4 网卡加入组播组，提升复杂 Wi-Fi 路由器环境下的发现成功率。
- **物理网卡优先与虚拟网卡降权**：
  - 自动过滤断开的网卡并降低 `vEthernet (WSL)`、Hyper-V、Docker、VMware、VirtualBox、VPN/Tunnel、Wi-Fi Direct 等虚拟接口优先级，使界面「本机局域网地址」与中继上报稳定优先显示真实的 Wi-Fi / 以太网 IP。
- **并发探测局域网直连**：
  - `connect_direct_lan` 升级为并发探测所有候选局域网 IP，任一地址连通即立刻返回并取消其余探测，不再被不可达的虚拟网卡 IP 拖慢切换速度。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.4.1-windows-x86_64.zip` | Windows 10/11 客户端（修复 WSL/多网卡局域网发现、中文/双语明暗主题 GUI、硬编硬解、Windows 服务） |
| `relaydesk-app-v0.4.1-linux-x86_64.tar.gz` | Linux 客户端（多网卡局域网发现优化、中文/双语明暗主题 GUI、Wayland + PipeWire、VA-API 硬编硬解） |
| `relaydesk-server-v0.4.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.4.0

发布 **RelayDesk v0.4.0** —— 面向普通用户的**全新现代 UI 重构版本**：全面升级简体中文 / 英文双语界面、浅色 / 深色主题一键切换、居中登录引导与清爽设备仪表盘、右侧可滚动设置抽屉、防溢出控屏工具栏与全屏顶部悬浮胶囊，以及更安全顺手的文件传输面板。

### 全新界面与交互体验

- **中英双语 + 浅色 / 深色主题持久化**：
  - 全面中文化界面文案（默认简体中文，顶部一键切换 `中文 / EN` 并实时同步已打开的控屏标签页与输入框占位提示，系统托盘同步支持双语）。
  - 支持浅色 / 深色外观一键切换并持久化保存；补齐系统窗口标题 `RelayDesk`，全面引入 `gpui-kit` 内置 Lucide 矢量图标、绿/黄/红状态圆点与清晰的视觉层级。
- **主界面减法重构与居中登录引导**：
  - 移除原先臃肿的常驻左侧配置栏（彻底解决 `720p` 与 `150%` 缩放下按钮截断问题）：未登录时居中展示简洁**登录卡片**（支持回车直接登录、加载状态、内联错误提示、折叠式 HTTP 代理选项，以及一键「暂不登录，仅使用局域网直连」）。
  - 顶部新增**「本机远控状态」卡片**：清晰展示本机名称、在线状态徽章、局域网 `IP:端口` 一键复制（带「已复制」反馈）与醒目的「允许远程控制」开关。
  - 设备列表新增可一键清空的搜索框与可折叠「局域网直连」输入条，清理原始 `LAN: [...]` 调试格式，并完善空列表新手引导与退出登录流程。
- **右侧可滚动设置抽屉**：
  - 统一收纳本机名称 / 局域网 PIN（提供独立「保存设置」按钮，无需重输密码）、中继服务器与 HTTP 代理、H.264 编解码策略、深色外观与最小化到托盘统一开关，以及 Windows 后台服务一键安装/卸载卡片，任意窗口高度与缩放比例下均可流畅滚动。
- **控屏工具栏瘦身与全屏悬浮胶囊**：
  - 顶部工具栏升级为高颜值精简图标栏：左侧显示系统图标、主机名与可点击的**延迟健康胶囊**（点击弹出连接详情卡片查看通道、解码器、分辨率、FPS/RTT 与码率）；右侧仅保留高频按钮（画质、适应/1:1、快捷键、文件含活跃传输计数、刷新画面、全屏、收起、断开），移除重复的 `Ctrl+Alt+Del` 按钮。
  - 进入全屏或点击收起后自动隐藏标签栏与完整工具栏，切换为顶部居中轻量悬浮胶囊，让远端画面 100% 占满屏幕。
- **文件传输面板交互升级与防误删**：
  - 文件夹与文件分别配专属图标，**点击整行文件夹即可直接进入**，新建目录支持回车确认；删除操作升级为行内**二次确认（确认删除 / 取消）**防止误删远端文件；活跃传输任务配备可视化进度条。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.4.0-windows-x86_64.zip` | Windows 10/11 客户端（全新中文/双语与明暗主题 GUI、Media Foundation 硬编硬解、光标/多屏、文件传输、托盘、一键装卸 Windows Service） |
| `relaydesk-app-v0.4.0-linux-x86_64.tar.gz` | Linux 客户端（全新中文/双语与明暗主题 GUI、Wayland + PipeWire、VA-API 硬编硬解/OpenH264 回落、D-Bus 系统托盘） |
| `relaydesk-server-v0.4.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，IDR 感知丢帧，附带 Caddyfile 与 systemd 模板，兼容旧版无缝升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.3.1

发布 **RelayDesk v0.3.1** —— 全面性能优化版本：聚焦降低高分屏（2K/4K）抓屏与编解码内存分配/拷贝开销、消除大剪贴板与高频鼠标导致的控制延迟、节省后台标签页/托盘资源，以及提升弱网中继丢帧后的画面恢复速度。

### 性能优化

- **零额外分配帧缓冲复用与跳过重复全帧对比**：
  - Windows DXGI 与 Linux PipeWire 抓屏新增 BGRA 帧缓冲复用池，避免每帧 8–33 MB 堆内存反复分配与清零；在 `stride == row_bytes` 时使用单次连续块拷贝。
  - 当 OS 抓屏器（如 Windows DXGI）已原生过滤静止帧时，编码器自动跳过重复的全帧 `memcmp` 与整帧缓存复制。
- **原地 NV12 打包与 Media Foundation 零拷贝解码**：
  - Windows Media Foundation 与 Linux VA-API 硬编管线改为原地打包写入单块连续 NV12 缓冲区（`bgra_to_nv12_packed`），消除 Y/UV 拼接拷贝；Media Foundation 解码端直接从锁定的 `IMFMediaBuffer` 指针转换为 BGRA，省去每帧 3–12 MB 中间拷贝。
- **动态帧率生效与 OpenH264 ABR 抖动抑制**：
  - 被控端在收到画质档位切换（`Smooth` / `Balanced` / `High`）时实时生效目标 `max_fps`，不再固定以 30 FPS 轮询采集。
  - OpenH264 软编 ABR 码率调整新增 ≥15% 变化阈值与 4 秒冷却期，避免网络轻微波动反复重建编码器并触发 IDR 卡顿风暴。
- **剪贴板异步线程化与高频鼠标移动合并节流**：
  - 将系统剪贴板轮询与 PNG 图片编解码全部下沉至独立后台线程（`ClipboardWorker`），彻底避免大截图复制阻塞键鼠控制与 RTT 心跳。
  - 控制端对高回报率鼠标（1000 Hz+）移动事件进行合并与 ~125 Hz（8 ms）节流，并在点击或滚轮操作前立即刷出精确坐标，显著降低弱网 `ctrl` 通道压力。
- **后台标签页 / 最小化托盘自动暂停视频流**：
  - 新增 `ControlMsg::SetStreamPaused` 协议：切换至非激活标签页或最小化窗口到系统托盘时，自动暂停远端视频采集、编码与流量传输；切回标签页或从托盘恢复窗口时立即恢复并补发 IDR 关键帧，多标签并发控屏显著降低 CPU/GPU 与 VPS 带宽占用。
- **VPS 中继服务端 IDR 感知智能丢帧**：
  - `relaydesk-server` 视频转发队列改为零拷贝解析帧头关键帧标记：新 IDR 到来时直接清空陈旧积压帧，发生队列溢出丢帧后自动丢弃残缺依赖 P 帧直至下一个 IDR 到达，消除弱网拥塞后的长时间花屏与马赛克恢复延迟。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.3.1-windows-x86_64.zip` | Windows 10/11 客户端（无黑框 GUI、Media Foundation 硬编硬解、光标/多屏、文件传输、托盘、一键装卸 Windows Service） |
| `relaydesk-app-v0.3.1-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire、VA-API 硬编硬解/OpenH264 回落、D-Bus 系统托盘） |
| `relaydesk-server-v0.3.1-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，新增 IDR 感知丢帧，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

## v0.3.0

发布 **RelayDesk v0.3.0** —— 全面补齐日常远程办公核心体验：**Windows 硬件光标同步**、**多显示器切换**、**文件传输与图片/文件剪贴板**、**原生中文输入法（IME）与系统组合键透传**、**多标签页并发控屏**、**全屏/1:1/自适应码率（ABR）**、**断线自动重连**、**跨平台系统托盘与 GUI 一键装卸 Windows 服务**、以及**历史/收藏设备列表**。

### 核心新特性

- **Windows 远端硬件光标形状与坐标同步**：
  - DXGI 抓屏通过 `GetFramePointerShape` 实时捕获 Monochrome（含高对比度 I-beam 描边）/ Color / MaskedColor 光标及位置并下发，控制端在 GPUI 画布上以原分辨率清晰叠加渲染（无 H.264 糊边，纯鼠标移动不触发多余帧编码）。
- **多显示器支持与热切换**：
  - Windows DXGI 枚举全部附加显示器，结合 `MOUSEEVENTF_VIRTUALDESK` 实现多屏（含负坐标副屏）精准鼠标坐标映射；Linux Wayland Portal 启用多流选择与 PipeWire 动态切换；多屏主机自动在查看器顶部工具栏显示 `M1` / `M2` 切换按钮。
- **文件传输与富剪贴板（文本 / 图片 / 文件）**：
  - 新增 64KB 停等流控分块文件传输引擎（复用现有 `ctrl` 通道且兼容旧版 VPS 服务端），查看器新增折叠式 **Files** 远端文件浏览器（支持目录/盘符浏览、多文件上传、一键下载、新建文件夹、删除、进度显示与随时取消）。
  - 剪贴板升级支持**纯文本 + PNG 压缩截图图片 + 跨机 `Ctrl+C` / `Ctrl+V` 文件自动暂存同步**（25 MB 以内复制文件自动暂存并写入远端系统文件剪贴板）。
- **原生中文输入法（IME）与系统组合键透传**：
  - 查看器接入 GPUI `EntityInputHandler`，原生支持 Windows 微软拼音/搜狗与 Linux Wayland fcitx5/ibus 候选框跟随与中文上屏（不产生重复 ASCII 字符），并在 Linux Wayland 被控端支持中文文本注入。
  - 新增 **Keys** 系统快捷键工具栏（`Win`、`Alt+Tab`、`Win+D`、`Win+E`、`Win+R`、`Win+L`、`TaskMgr`、`PrtSc`、`Ctrl+Alt+Del`），Windows 侧额外支持可选 `WH_KEYBOARD_LL` 系统键捕获模式（失焦/切标签自动释放）。
- **多标签页同时控制多台机器**：
  - 主界面升级为常驻顶部 Tab 栏，可在 `Devices` 设备列表与多台远端主机并发会话间无缝切换、独立关闭并防重复连接。
- **视图控制（全屏 / Fit / 1:1）与自适应码率（ABR）**：
  - 工具栏新增 **Full / Exit Full** 全屏切换、**Fit / 1:1** 缩放切换（支持 1:1 原始像素滚动查看 2K/4K 桌面），以及 **Auto ABR / Smooth (1.5M) / Balanced (4M) / High (8M)** 画质挡位与基于 RTT/丢帧的自动码率调节。
- **断线自动重连（支持远端重启恢复）**：
  - 所有远程会话均支持指数退避自动重连（`2s -> 4s -> 8s -> 15s`），配合 Windows Service 可在远端电脑重启后自动回连至锁屏界面，并在查看器内提供「立即重连 / 取消」浮层；同时修复被控端停止共享时立即释放直连端口与断开活跃会话。
- **系统托盘与 Windows GUI 一键装卸服务**：
  - Windows 使用原生 `Shell_NotifyIconW`、Linux 使用纯 Rust D-Bus `ksni`（零 GTK 依赖）实现系统托盘与关闭窗口最小化到托盘；Windows 设置栏新增一键 UAC 提权安装/卸载 `RelayDeskService` 按钮与状态检测。
- **历史连接与收藏设备列表**：
  - 自动持久化最近连接的 Relay 设备与局域网直连（含 IP/端口/PIN），支持星标 `★` 收藏置顶、顶部搜索框实时过滤、一键重连与移除。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.3.0-windows-x86_64.zip` | Windows 10/11 客户端（无黑框 GUI、Media Foundation 硬编硬解、光标/多屏、文件传输、托盘、一键装卸 Windows Service） |
| `relaydesk-app-v0.3.0-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire、VA-API 硬编硬解/OpenH264 回落、D-Bus 系统托盘） |
| `relaydesk-server-v0.3.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，附带 Caddyfile 与 systemd 模板，兼容旧版服务端无缝升级） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

### 快速使用提示

- **Windows 一键安装后台服务**：打开 `relaydesk-app.exe` 登录并保存账号后，直接在左侧设置栏点击 **`Install (UAC)`** 即可自动提权安装并启动 `RelayDeskService`（支持远程锁屏解锁与 UAC 穿透）。
- **自定义端口与多台同时控制**：服务器地址支持 `https://remote.gewei.fun:8443` 等任意端口；连接第一台机器后点击顶部 **`Devices`** 标签可继续连接第 2、3 台机器并行操作。

## v0.2.0

发布 **RelayDesk v0.2.0** —— 正式支持 **Windows 远程锁屏解锁与 UAC 穿透**、**跨平台 H.264 硬件编解码（自动回落软解）**、**Linux 全静态 `musl` 服务端** 及多项桌面体验优化。

### 新增特性

- **Windows 远程锁屏解锁与 UAC 穿透（Windows Service）**：
  - 新增 Session 0 Windows Service（`RelayDeskService`，支持 `--install-service` / `--uninstall-service` / `--service`），以 `LocalSystem` 权限开机自启，自动跟随活跃控制台会话拉起受控工作进程。
  - DXGI 抓屏与 `SendInput` 键鼠注入自动检测并切换至当前活动输入桌面（`Default` / `Winlogon`），完整支持锁屏界面与 UAC 提权安全桌面。
  - 协议新增 `ControlMsg::SendCtrlAltDel`，控制端工具栏新增 **`Ctrl+Alt+Del`** 按钮，通过 Named Pipe IPC 调用服务侧 `sas.dll` 的 `SendSAS(FALSE)` 唤醒系统登录框。
  - 客户端 GUI 自动检测运行中的 Windows Service，共享 `C:\ProgramData\relaydesk\config.json` 配置并在登录/切换编解码器后自动热重载服务，避免与后台服务冲突占用局域网直连端口。
- **跨平台 H.264 硬编硬解与自动回落**：
  - **Windows**：基于 Media Foundation（`MFTEnumEx` 硬件编码器 + `CMSH264DecoderMFT` DXVA 硬件解码器 + `IMFDXGIDeviceManager` + `CODECAPI_AVLowLatencyMode`）实现硬件 H.264 编解码，原生支持 NVENC / Intel QSV / AMD AMF。
  - **Linux**：基于 `kodecs-vaapi` 运行时动态加载 `libva.so.2` 实现 VA-API 硬件 H.264 编解码，零编译期 `libva-dev` 头文件依赖。
  - 设置栏新增 **Video Codec (H.264)** 切换选项（`Auto (HW -> SW)` / `Software (OpenH264)` / `Hardware Only`）及 SIMD `BGRA <-> NV12` 转换；无硬件编解码器时自动无缝回落至 `OpenH264`，并在远程查看器顶部状态栏实时显示当前解码后端。
- **Linux VPS 全静态服务端与优雅退出**：
  - `relaydesk-server` 切换为 `x86_64-unknown-linux-musl` 全静态构建，零 glibc 版本依赖，兼容任意主流 Linux VPS。
  - 内置 `SIGTERM` / `SIGINT` 优雅退出，附带开箱即用的 `deploy/relaydesk-server.service` systemd 模板。

### 改进与修复

- **支持自定义 HTTPS/WSS 端口**：支持在服务器地址直接填写 `https://remote.gewei.fun:8443`、`wss://remote.gewei.fun:8443`、`remote.gewei.fun:8443` 等任意自定义端口（不再仅提示 `443`），并兼容大小写协议头、末尾 `/` 与 IPv6 字面量。
- **消除 Windows Release 控制台黑框**：Windows Release 版本启用 `windows_subsystem = "windows"`，双击 `.exe` 无任何黑框闪烁；在 PowerShell / CMD 中带参数运行（如 `--install-service` / `--help` / `--host-only`）时自动通过 `AttachConsole` 附着父终端显示输出。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.2.0-windows-x86_64.zip` | Windows 10/11 客户端（无黑框 GUI、Media Foundation 硬编硬解、Windows Service 锁屏/UAC 支持） |
| `relaydesk-app-v0.2.0-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire、运行时动态 VA-API 硬编硬解 / OpenH264 自动回落） |
| `relaydesk-server-v0.2.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

### 快速使用提示

- **Windows 启用锁屏解锁与 UAC 穿透**：先打开 `relaydesk-app.exe` 登录并保存账号，再以**管理员身份**运行 `.\relaydesk-app.exe --install-service` 即可注册并启动后台服务（卸载使用 `--uninstall-service`）。
- **自定义端口连接**：在客户端服务器地址直接填入如 `https://remote.gewei.fun:8443` 或 `remote.gewei.fun:8443` 即可。

## v0.1.0

首次发布 **RelayDesk v0.1.0** —— 面向仅开放 443 端口内网环境的轻量级 Rust 远程桌面工具。

### 核心特性

- **原生 HTTPS / WSS 443 中继穿透**：被控端与控制端均主动出站连接 `wss://<你的域名>`（配合 VPS 上的 Caddy 自动 HTTPS 反代），无需额外部署 `wstunnel` 或配置端口转发；同时内置企业内网 `HTTP CONNECT` 代理支持。
- **局域网免中继直连**：同一局域网内发起连接时自动探测 TCP 直连（400ms 超时无缝回落至 WSS 中继），并支持纯局域网 UDP 广播发现与手动 `IP:Port` + PIN 直连。
- **双通道分离与低延迟流控**：视频流（`video`）与控制信令（`ctrl`）拆分独立通道，规避 TCP 队头阻塞；服务端视频中继采用有界队列并自动丢弃积压旧帧，保持低延迟。
- **H.264 视频管线**：基于 `OpenH264` + SIMD `yuvutils-rs` 软编软解，支持静止画面跳过编码、按需强制关键帧（IDR）及动态分辨率自适应（架构已预留硬编硬解扩展 trait）。
- **跨平台互控（Windows 10+ & Linux Wayland）**：
  - **Windows 10+**：DXGI Desktop Duplication 主屏抓屏 + Win32 `SendInput` 键鼠注入（支持组合键/修饰键与 UTF-16 文本输入）。
  - **Linux（Wayland）**：基于 `xdg-desktop-portal`（`RemoteDesktop` + `ScreenCast` 联合会话、`restore_token` 持久化）+ PipeWire 实时画面采集，无需 root 权限。
- **现代化桌面界面**：基于 `gpui` + `gpui-kit v1.1` 构建，支持动态 BGRA `RenderImage` 显存防泄漏渲染、文本剪贴板双向同步，并提供 `--host-only` 无头模式（同时为后期 Windows Service 锁屏/UAC 穿透预留入口）。
- **独立 VPS 服务端**：单二进制 `relaydesk-server`，内置 SQLite + Argon2 账号管理 CLI（`user add/passwd/delete/list`）、JWT 鉴权、多租户设备隔离，附带 [deploy/Caddyfile](deploy/Caddyfile) 示例。

### 发行包说明

| 文件 | 说明 |
| :--- | :--- |
| `relaydesk-app-v0.1.0-windows-x86_64.zip` | Windows 10/11 客户端（控制端 + 被控端，含 `--host-only`） |
| `relaydesk-app-v0.1.0-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire 支持，控制端 + 被控端） |
| `relaydesk-server-v0.1.0-linux-x86_64-musl.tar.gz` | Linux VPS 全静态服务端（零 glibc 依赖，附带 Caddyfile 与 systemd 模板） |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

### 快速开始与注意事项

- **VPS 部署**：运行 `relaydesk-server user add <用户名> <密码>` 创建账号，执行 `relaydesk-server serve --listen 127.0.0.1:9000`，再由 Caddy 反代 `443` 端口即可。
- **Windows 被控端**：如需远程操作管理员权限窗口（如任务管理器），请右键“以管理员身份运行”；锁屏解锁与 UAC 安全桌面将在后续 Windows Service 版本支持。
- **Linux Wayland 被控端**：需桌面环境提供 `xdg-desktop-portal` 的 `RemoteDesktop`/`ScreenCast` 后端（如 GNOME、KDE、wlroots）与 PipeWire，运行时需系统安装 `libxkbcommon` 与 `libpipewire-0.3`。
