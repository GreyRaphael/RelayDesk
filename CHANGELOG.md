# 更新日志 (Changelog)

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
| `relaydesk-server-v0.1.0-windows-x86_64.zip` | Windows 服务端二进制与 Caddy 配置示例 |
| `relaydesk-app-v0.1.0-linux-x86_64.tar.gz` | Linux 客户端（Wayland + PipeWire 支持，控制端 + 被控端） |
| `relaydesk-server-v0.1.0-linux-x86_64.tar.gz` | Linux VPS 服务端二进制与 Caddy 配置示例 |
| `SHA256SUMS.txt` | 所有构建产物的 SHA256 校验值 |

### 快速开始与注意事项

- **VPS 部署**：运行 `relaydesk-server user add <用户名> <密码>` 创建账号，执行 `relaydesk-server serve --listen 127.0.0.1:9000`，再由 Caddy 反代 `443` 端口即可。
- **Windows 被控端**：如需远程操作管理员权限窗口（如任务管理器），请右键“以管理员身份运行”；锁屏解锁与 UAC 安全桌面将在后续 Windows Service 版本支持。
- **Linux Wayland 被控端**：需桌面环境提供 `xdg-desktop-portal` 的 `RemoteDesktop`/`ScreenCast` 后端（如 GNOME、KDE、wlroots）与 PipeWire，运行时需系统安装 `libxkbcommon` 与 `libpipewire-0.3`。
