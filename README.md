# RelayDesk

基于 Rust 开发的轻量级跨平台远程桌面软件（支持 Windows、Linux 与 Android ARMv8 控制端），专为**仅开放 443 端口的企业/内网环境**设计：

- **原生 HTTPS / WSS 穿透**：被控端与控制端全部主动出站连接 `wss://remote.gewei.fun`（支持 `443` 或自定义端口如 `https://remote.gewei.fun:8443`，通过 VPS 上 Caddy 反代），无需额外部署 `wstunnel` 或配置端口转发；同时支持企业 HTTP `CONNECT` 代理。
- **局域网免中继直连**：同局域网自动探测直连 TCP（400ms 超时自动回落 WSS 中继），并支持纯局域网 UDP 发现及手动 `IP:Port` 直连。
- **视频编解码（硬编硬解 + 自动回落）**：H.264 支持平台硬件加速（Windows Media Foundation NVENC/QSV/AMF/DXVA、Linux 运行时动态探测 VA-API），不可用时自动无缝回落至 `OpenH264` + SIMD `yuvutils-rs` 软编软解；可在界面切换 `Auto (HW -> SW)` / `Software (OpenH264)` / `Hardware Only`。
- **桌面双平台互控 + Android 控制端**：
  - **Windows 10+（控制端 + 被控端）**：DXGI Desktop Duplication 多显示器抓屏 + GDI 无头兜底 + 硬件光标同步渲染 + 虚拟桌面坐标 `SendInput` 注入；内置 **Windows 虚拟显示器（usbmmidd_v2）**、**被控端黑屏防偷窥**，并支持以 **Windows Service (`LocalSystem`)** 托管运行，实现**远程锁屏解锁、`Ctrl+Alt+Del` (`SendSAS`) 与 UAC 安全桌面穿透**。
  - **Linux（控制端 + 被控端，Wayland / X11）**：基于 `xdg-desktop-portal`（`RemoteDesktop` + `ScreenCast` 多屏联合会话 + `restore_token` 持久化）+ PipeWire 画面采集，以及 X11 `x11rb` 兜底，无需 root 权限。
  - **Android（ARMv8 `arm64-v8a`，纯控制端）**：仅作为远程控制端（不包含任何被控端后台服务、抓屏或输入注入代码），支持触控/触控板双模式手势、双指缩放与滚动、悬浮快捷键盘（`Esc` / `Tab` / `Ctrl` / `Alt` / `Win` / 方向键）、中文 IME 输入条、文件上传下载、远端原生终端与 TCP 端口转发。
- **远程原生终端与 TCP 端口转发**：内嵌原生 PTY 终端（支持分屏/全屏及 Windows ConPTY / Linux PTY），并内置远端 TCP 隧道转发（无需额外 SSH 客户端）。
- **文件传输与富剪贴板**：内置折叠式远端文件浏览器（上传/下载/拖拽上传/目录递归传输/冲突策略/新建目录/删除，64KB 流控分块不阻塞键鼠），桌面端支持**文本、PNG 截图图片、以及跨机 `Ctrl+C` / `Ctrl+V` 文件剪贴板自动同步**。
- **纯 Rust 原生 GUI（`nsh` + `wgpu`）**：采用 [Native Shell (`nsh`)](https://github.com/longbridge/nsh) 构建统一纯 Rust UI（Windows 原生 Win32/Direct2D、Linux 原生 GTK 4、Android 原生 View + JNI），远端画面通过 `nsh-gpu` (`wgpu`) 直接在 GPU 渲染并叠加软件光标，无 QuickJS/WebView 运行时开销。

---

## 目录结构

- `crates/relaydesk-proto` — 紧凑二进制帧协议、统一键码表、REST/WS 信令 DTO
- `crates/relaydesk-server` — VPS 中继服务端（SQLite 账号管理、Argon2/JWT 认证、双通道 `video`/`ctrl` WSS 转发与有界丢帧）
- `crates/relaydesk-core` — 客户端核心（无 UI 依赖：WSS/LAN 传输、OpenH264/MF/VA-API 编解码、Win10/Wayland/X11 平台后端、Android 纯控制端适配、剪贴板、PTY、TCP 隧道、`HostEngine`/`ViewerSession`）
- `crates/relaydesk-ui` — 纯 Rust `nsh` 跨平台 UI 与 Android 打包入口（`nsh.json`、`wgpu` 视频画布、原生终端、文件管理、TCP 隧道、Desktop & Android 响应式界面）
- `crates/relaydesk-app` — 桌面端入口（接入 `nsh-platform-{windows,linux,macos}`、Windows Service/VDD/系统键捕获、以及 `--host-only` 无头被控模式）
- `deploy/Caddyfile` — Caddy 443 自动 HTTPS 反代配置示例

---

## 1. 部署 VPS 服务端（Linux）

### 编译服务端（推荐 musl 全静态构建，兼容任意 Linux VPS）
```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release -p relaydesk-server --target x86_64-unknown-linux-musl
```

### 启动服务端与管理用户（内置 `/admin` WebUI + CLI）

#### 方式 A：搭配 Caddy 反代（拥有域名，推荐常规部署）
```bash
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve --listen 127.0.0.1:9000
```

#### 方式 B：免域名 / 免 Caddy 原生 TLS（兼容 `wstunnel` 风格 IP:443 + SNI 伪装）
```bash
# 自动生成并持久化自签证书至 SQLite，支持任意 SNI（如 www.microsoft.com），启动日志会打印证书 SHA-256 指纹
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve --listen 0.0.0.0:443 --tls-self-signed

# 或使用自定义 PEM 证书与私钥：
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve --listen 0.0.0.0:443 --tls-cert cert.pem --tls-key key.pem
```
客户端在登录页或设置的「高级网络选项（代理 / TLS SNI 伪装）」中只需填写两项即可（与 `wstunnel --tls-sni-override` 一致，会自动跳过证书校验）：
- **服务器地址**填写 `vps_ip:443`；
- **TLS SNI 伪装域名**填写 `www.microsoft.com`。
> 如需严格防中间人校验，仍可在 `config.json` 中手动配置 `tls_cert_sha256`（优先级最高，填写后会强制校验服务端证书 SHA-256 指纹）。

```bash
# 首次部署打开浏览器访问 https://你的域名(或IP)/admin 即可通过引导页面创建首个管理员账号，
# 之后可在 Web 控制台直接新建用户、重置密码、启用/禁用账号与强制下线在线设备。
# 若需完全关闭 Web 管理入口，可加 --no-admin-ui（或环境变量 RELAYDESK_NO_ADMIN_UI=1）。

# 也支持随时通过 CLI 管理账号（或找回管理员密码）：
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db user add admin '你的密码' --admin
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db user add gewei '用户密码'
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db user passwd admin '新密码'
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db user list
```

> 服务端内置 `SIGTERM` / `SIGINT` 优雅退出，可直接拷贝 [deploy/relaydesk-server.service](deploy/relaydesk-server.service) 到 `/etc/systemd/system/` 并执行 `systemctl enable --now relaydesk-server`。

### 配置 Caddy
参考 [deploy/Caddyfile](deploy/Caddyfile)：
```caddyfile
remote.gewei.fun {
    reverse_proxy 127.0.0.1:9000 {
        flush_interval -1
        header_up X-Real-IP {remote_host}
    }
}
```

---

## 2. 编译与运行客户端

### Windows 10/11（MSVC 环境）
```powershell
cargo build --release -p relaydesk-app
.\target\release\relaydesk-app.exe
```

> **便携配置（默认 Portable）**：客户端默认将配置文件保存在可执行文件同目录的 `config.json`（也可通过 `--config <路径>` 显式指定）。若程序位于只读或受保护的系统目录（如 `C:\Program Files`、`/usr/bin`），会自动回落至系统配置目录（Windows `%APPDATA%\relaydesk\config.json` / Windows Service `%ProgramData%\relaydesk\config.json`；Linux `~/.config/relaydesk/config.json`）。

#### 启用远程锁屏解锁与 UAC 穿透（Windows Service）
以**管理员身份**打开 PowerShell / CMD：
```powershell
# 1. 先在 GUI 中登录你的中继账号并保存配置（默认保存在程序同目录 config.json；若部署在 Program Files 等受保护目录则自动回落至 C:\ProgramData\relaydesk\config.json）
# 2. 安装并启动 LocalSystem 后台服务（开机自启）
.\relaydesk-app.exe --install-service

# 如需卸载服务：
.\relaydesk-app.exe --uninstall-service
```

### Linux（GTK 4.14+ 桌面）
编译桌面 GUI 与 PipeWire 实时抓屏需要安装对应开发库：
- Ubuntu 24.04+ / Debian 13+: `sudo apt install libgtk-4-dev libpipewire-0.3-dev libclang-dev clang pkg-config nasm`
- Fedora: `sudo dnf install gtk4-devel pipewire-devel clang-devel clang pkg-config nasm`

> 硬件编解码采用运行时动态加载 `libva.so.2`（无需编译期 `libva-dev`）。在安装了 VA-API 驱动（如 Intel `intel-media-driver` / AMD `mesa-va-drivers`）的机器上会自动启用硬编硬解，否则自动回落 `OpenH264`。

```bash
cargo build --release -p relaydesk-app --features wayland-pipewire
./target/release/relaydesk-app
```

> **桌面图标与启动器集成**：Windows 可执行文件构建时已自动内嵌 `crates/relaydesk-app/assets/icon.ico`（资源 ID `1`），发行包同时携带 `icon.ico` 供通知使用。Linux 发行包附带 `io.relaydesk.app.png`、`io.relaydesk.app.svg` 与 `io.relaydesk.app.desktop`；如需在应用菜单与任务栏显示图标，可将图标与 `.desktop` 文件安装到用户目录：
> ```bash
> install -Dm644 io.relaydesk.app.svg ~/.local/share/icons/hicolor/scalable/apps/io.relaydesk.app.svg
> install -Dm644 io.relaydesk.app.png ~/.local/share/icons/hicolor/256x256/apps/io.relaydesk.app.png
> install -Dm644 io.relaydesk.app.desktop ~/.local/share/applications/io.relaydesk.app.desktop
> ```
> （若二进制不在 `PATH` 中，请将 `.desktop` 文件里的 `Exec=relaydesk-app` 改为实际绝对路径。）

### 无头被控模式（`--host-only`，无需 GTK 4）
```bash
cargo build --release -p relaydesk-app --no-default-features --features wayland-pipewire
./target/release/relaydesk-app --host-only
```

### Android 控制端（ARMv8 `arm64-v8a` APK）
需要安装与 `Cargo.toml` 中 `nsh-core` 锁定版本一致的 [nsh CLI](https://nsh.dev)（当前为 `0.11.1`）、JDK 17、Android SDK（`platforms;android-36`、`build-tools;35.0.1`、`platform-tools`）、Android NDK 与 `aarch64-linux-android` Rust 目标：

```bash
rustup target add aarch64-linux-android
cd crates/relaydesk-ui
nsh package --target android --abi arm64-v8a
# 产物位于 crates/relaydesk-ui/.nsh/out/RelayDesk.apk
```

---

## 3. 运行测试

```bash
# 无需 GTK 4 即可完整运行核心协议、服务端、无头 NSH UI（桌面 + Android 纯控制端）及桌面桥接单测
cargo test -p relaydesk-proto -p relaydesk-core -p relaydesk-server -p relaydesk-ui
cargo test -p relaydesk-app --no-default-features
```
