# RelayDesk

基于 Rust 开发的轻量级远程桌面软件，专为**仅开放 443 端口的企业/内网环境**设计：

- **原生 HTTPS / WSS 穿透**：被控端与控制端全部主动出站连接 `wss://remote.gewei.fun`（支持 `443` 或自定义端口如 `https://remote.gewei.fun:8443`，通过 VPS 上 Caddy 反代），无需额外部署 `wstunnel` 或配置端口转发；同时支持企业 HTTP `CONNECT` 代理。
- **局域网免中继直连**：同局域网自动探测直连 TCP（400ms 超时自动回落 WSS 中继），并支持纯局域网 UDP 发现及手动 `IP:Port` 直连。
- **视频编解码（硬编硬解 + 自动回落）**：H.264 支持平台硬件加速（Windows Media Foundation NVENC/QSV/AMF/DXVA、Linux 运行时动态探测 VA-API），不可用时自动无缝回落至 `OpenH264` + SIMD `yuvutils-rs` 软编软解；可在界面切换 `Auto (HW -> SW)` / `Software (OpenH264)` / `Hardware Only`。
- **双平台互控与多屏 / 光标同步**：
  - **Windows 10+**：DXGI Desktop Duplication 多显示器抓屏 + 硬件光标形状/坐标同步渲染 + 虚拟桌面坐标 `SendInput` 注入；支持以 **Windows Service (`LocalSystem`)** 托管运行，实现**远程锁屏解锁、`Ctrl+Alt+Del` (`SendSAS`) 与 UAC 安全桌面穿透**。
  - **Linux（Wayland）**：基于 `xdg-desktop-portal`（`RemoteDesktop` + `ScreenCast` 多屏联合会话 + `restore_token` 持久化）+ PipeWire 画面采集，无需 root 权限。
- **文件传输与富剪贴板**：内置折叠式远端文件浏览器（上传/下载/新建目录/删除，64KB 流控分块不阻塞键鼠），支持**文本、PNG 截图图片、以及跨机 `Ctrl+C` / `Ctrl+V` 文件剪贴板自动同步**。
- **中文输入法（IME）、系统快捷键与多标签页**：接入 GPUI 原生 `EntityInputHandler` 支持本地中文输入法流畅上屏；提供系统组合键快捷栏（`Win` / `Alt+Tab` / `Win+D` / `Win+E` / `Win+R` / `Win+L` / `TaskMgr` / `PrtSc` / `Ctrl+Alt+Del`）及 Windows 可选 `WH_KEYBOARD_LL` 捕获模式；支持**多标签页同时控制多台机器**。
- **画质/缩放、断线重连、托盘与历史设备**：支持**全屏 / 适应窗口 (`Fit`) / `1:1` 原始分辨率**、**自动码率 ABR / 流畅 / 均衡 / 高清**画质切换、**远端重启/断网指数退避自动重连**、**Windows/Linux 系统托盘驻留**、**Windows GUI 一键 UAC 安装/卸载后台服务**，以及**历史连接与星标收藏设备列表（支持实时搜索）**。
- **桌面 GUI**：`gpui` + `gpui-kit v1.1`（Windows Release 无黑框启动，终端传参时自动附着父控制台输出）。

---

## 目录结构

- `crates/relaydesk-proto` — 紧凑二进制帧协议、统一键码表、REST/WS 信令 DTO
- `crates/relaydesk-server` — VPS 中继服务端（SQLite 账号管理、Argon2/JWT 认证、双通道 `video`/`ctrl` WSS 转发与有界丢帧）
- `crates/relaydesk-core` — 客户端核心（无 UI 依赖：WSS/LAN 传输、OpenH264 编解码、Win10/Wayland 平台后端、剪贴板、`HostEngine`/`ViewerSession`）
- `crates/relaydesk-app` — `gpui-kit v1.1` 桌面客户端（兼支持 `--host-only` 无头模式）
- `deploy/Caddyfile` — Caddy 443 自动 HTTPS 反代配置示例

---

## 1. 部署 VPS 服务端（Linux）

### 编译服务端（推荐 musl 全静态构建，兼容任意 Linux VPS）
```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release -p relaydesk-server --target x86_64-unknown-linux-musl
```

### 创建账号并启动
```bash
# 创建登录账号（数据存在 SQLite 中）
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db user add gewei '你的密码'

# 直接启动（或使用 deploy/relaydesk-server.service 托管给 systemd）
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve --listen 127.0.0.1:9000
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

### Windows 10（MSVC 环境）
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
服务启动后：
- Session 0 守护进程会自动在当前活跃控制台会话拉起 `SYSTEM` 权限的被控工作进程，并在 `Default` 与 `Winlogon`（锁屏/UAC）桌面之间自动切换抓屏与键鼠注入；
- 控制端顶部工具栏可直接点击 **`Ctrl+Alt+Del`** 触发安全注意序列（`SendSAS`）唤醒锁屏登录框；
- 再次打开桌面 GUI 会自动识别服务状态，并可通过 Named Pipe 通知服务热重载配置。

### Linux（Wayland 桌面）
编译 GUI 与 PipeWire 实时抓屏需要安装对应开发库：
- Fedora / CentOS Stream: `sudo dnf install libxkbcommon-devel pipewire-devel fontconfig-devel freetype-devel`
- Ubuntu / Debian: `sudo apt install libxkbcommon-dev libpipewire-0.3-dev libfontconfig1-dev libfreetype6-dev`

> 硬件编解码采用运行时动态加载 `libva.so.2`（无需编译期 `libva-dev`）。在安装了 VA-API 驱动（如 Intel `intel-media-driver` / AMD `mesa-va-drivers`）的机器上会自动启用硬编硬解，否则自动回落 `OpenH264`。

```bash
cargo build --release -p relaydesk-app --features wayland-pipewire
./target/release/relaydesk-app
```

### 无头被控模式（`--host-only`）
```bash
./target/release/relaydesk-app --host-only
```

---

## 3. 运行测试

```bash
cargo test --workspace
```
