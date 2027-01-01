# RelayDesk

基于 Rust 开发的轻量级跨平台远程桌面软件（支持 Windows、Linux（X11 与默认启用的 Wayland PipeWire）以及 Android ARMv8 纯控制端；暂不支持 macOS），专为**仅开放 443 端口的企业/内网环境**设计：

- **原生 HTTPS / WSS 穿透**：被控端与控制端全部主动出站连接 `wss://remote.gewei.fun`（支持 `443` 或自定义端口如 `https://remote.gewei.fun:8443`，通过 VPS 上 Caddy 反代；启用 TLS 会话复用与 HTTP 长连接池），无需额外部署 `wstunnel` 或配置端口转发；同时支持企业 HTTP `CONNECT` 代理。
- **智能局域网免中继直连**：服务端按被控端与控制端公网源 IP 自动比对过滤不可达内网候选（跨网 0 ms 直接发起 WSS 中继）；同公网/同网段下并发竞速直连 TCP（仅匹配本地子网时给予 35 ms 优先窗口，否则 0 ms 并发，400 ms 超时回落 WSS 中继），并支持纯局域网 UDP 发现及手动 `IP:Port` 直连。
- **低首帧 H.265/H.264 硬编硬解与自适应画质**：全链路支持 **H.265 (HEVC) 与 H.264** 自动协商与运行期回退——Windows 被控端采用 Media Foundation 硬编（H.265/H.264，内置待命行为验证与运行期健康自愈，异常依次降级至 H.264 硬编 / `OpenH264` 软编）；Windows 控制端通过独立精简 FFmpeg 解码库 `relaydesk_ffdec.dll` 解码（`D3D11VA → DXVA2` 硬解，支持 H.265/H.264，异常或指定时使用 FFmpeg 低延迟软解；缺失 DLL 时直接报错，不做隐式回退）；Linux 运行时动态探测 VA-API（H.265/H.264 硬编硬解）并辅以 `OpenH264` 软编软解；Android 使用 `MediaCodec` H.265/H.264 硬解（异常回退 `OpenH264`）。结合**跨会话预热缓存、握手期预抓预编首帧 IDR、控制端并行预创建解码器、相对 RTT 基准 ABR 与滚动静止后清晰度精修补帧**，大幅压低首帧与重连延迟。设置页按角色拆分：「本机与访问安全 → 画面编码（共享本机）」（`自动 (含 H.265)` / `仅 H.264` / `仅软编`）与「远程观看与外观 → 画质模式 / 解码格式 / 解码方式」，实时展示本机硬件能力与确切降级去向。
- **桌面双平台互控 + Android 控制端**：
  - **Windows 10+（控制端 + 被控端）**：DXGI Desktop Duplication 多显示器抓屏 + GDI 静止首帧/无头兜底 + 硬件光标同步渲染 + 虚拟桌面坐标 `SendInput` 注入；控制端采用**原生 Direct2D 内联视频渲染**（全显卡通用，彻底解决非 D3D12 显卡黑屏与冷启动延迟），并随包附带必选解码库 **`relaydesk_ffdec.dll`**；内置 **Windows 虚拟显示器（usbmmidd_v2，无头主机接入时自动启用）**、**被控端黑屏防偷窥**，并支持以 **Windows Service (`LocalSystem`)** 托管运行，实现**远程锁屏解锁、`Ctrl+Alt+Del` (`SendSAS`) 与 UAC 安全桌面穿透**。
  - **Linux（控制端 + 被控端，X11 + 默认启用 Wayland PipeWire）**：基于 `xdg-desktop-portal`（`RemoteDesktop` + `ScreenCast` 多屏联合会话 + `restore_token` 持久化）+ 默认启用的 PipeWire 画面采集，以及 X11 `x11rb` 兜底，无需 root 权限。
  - **Android（ARMv8 `arm64-v8a`，纯控制端）**：仅作为远程控制端（不包含任何被控端后台服务、抓屏或输入注入代码），支持 `MediaCodec` H.265/H.264 硬解与并行预热、鼠标模式（单指移动/轻触左键/长按右键/双击拖选/三指滚轮/双指缩放与平移、可选右侧滚轮与底部 L/R 键）与激活输入两态交互、多显示器切换、快捷组合键与 `Fn → F1–F12`、中文 IME 输入条、新版远端文件浏览（右侧竖三点操作菜单）与全屏远端原生终端。
- **远程原生终端与 TCP 端口转发**：内嵌原生 PTY 终端（支持分屏/全屏及 Windows 原生 ConPTY / Linux PTY，自动处理重定向父进程 stdio 隔离与退出尾包刷新），桌面端内置远端 TCP 隧道转发（无需额外 SSH 客户端）。
- **文件传输、富剪贴板与诊断信息**：内置折叠式远端文件浏览器（右侧竖三点行操作菜单支持下载/重命名/删除，以及上传/拖拽上传/目录递归传输/冲突策略/新建目录，64KB 流控分块不阻塞键鼠）；桌面端支持**文本、PNG 截图图片、以及跨机 `Ctrl+C` / `Ctrl+V` 文件剪贴板自动同步**；会话内「连接详情」支持**一键复制全部诊断信息**及文本选中（发生编码或解码降级时同步展示具体降级去向与原因），便于排查网络与编解码状态。
- **纯 Rust 原生 GUI（`nsh` + Direct2D / `wgpu`）**：采用 [Native Shell (`nsh`)](https://github.com/longbridge/nsh) 构建统一纯 Rust UI（Windows 原生 Win32/Direct2D、Linux 原生 GTK 4、Android 原生 View + JNI），Windows 端通过原生 Direct2D (`relaydesk.video`) 直接渲染，Linux 与 Android 端通过 `nsh-gpu` (`wgpu`) 在 GPU 渲染并叠加软件光标，无 QuickJS/WebView 运行时开销。

---

## 目录结构

- `crates/relaydesk-proto` — 紧凑二进制帧协议（协议 v3 握手校验，含 H.265/H.264 能力协商与运行期回退）、统一键码表、REST/WS 信令 DTO
- `crates/relaydesk-server` — VPS 中继服务端（SQLite 账号管理、Argon2/JWT 认证、源 IP 比对过滤内网候选、双通道 `video`/`ctrl` WSS 直转透传 TCP 背压）
- `crates/relaydesk-core` — 客户端核心（无 UI 依赖：WSS/LAN 并发竞速传输、FFmpeg DLL (`relaydesk_ffdec.dll`) / MF / VA-API / MediaCodec / OpenH264 编解码与预热缓存、Win10/Wayland/X11 平台后端、Android 纯控制端适配、剪贴板、PTY、TCP 隧道、`HostEngine`/`ViewerSession`）
- `crates/relaydesk-ui` — 纯 Rust `nsh` 跨平台 UI 与 Android 打包入口（`nsh.json`、`wgpu` 视频画布、原生终端、文件管理、TCP 隧道、Desktop & Android 响应式界面）
- `crates/relaydesk-app` — 桌面端入口（接入 `nsh-platform-{windows,linux}`、Windows Direct2D 视频组件、Windows `relaydesk-app.com` 控制台包装器、Windows Service/VDD/系统键捕获、以及 `--host-only` 无头被控模式）
- `tools/ffdec-dll` — Windows 精简 FFmpeg（LGPL-2.1+）解码 DLL 构建脚本与 C ABI 封装
- `deploy/Caddyfile` — Caddy 443 自动 HTTPS 反代配置示例

---

## 1. 部署 VPS 服务端（Linux）

### 获取或编译服务端
可直接从 GitHub Releases 下载预编译全静态包 `relaydesk-server-*-linux-x86_64-musl.tar.gz`，或自行用 musl 静态构建（兼容任意 Linux VPS）：
```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release -p relaydesk-server --target x86_64-unknown-linux-musl
```

### 最简快速部署（systemd + Caddy，免 CLI 建账号）

适合将二进制与数据库统一放在同一目录（如 `/root/relaydesk`）、使用默认 `127.0.0.1:9000` 并由已有 Caddy 负责 HTTPS 反代的场景：

1. **放入二进制并注册 systemd 服务**（默认在工作目录自动生成 `relaydesk.db` 并监听 `127.0.0.1:9000`，JWT 密钥自动持久化）：
```bash
chmod +x /root/relaydesk/relaydesk-server

cat > /etc/systemd/system/relaydesk-server.service <<'EOF'
[Unit]
Description=RelayDesk Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/root/relaydesk
ExecStart=/root/relaydesk/relaydesk-server serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now relaydesk-server
```

2. **配置 Caddy 反代**（添加到你的 `Caddyfile` 后重载 Caddy，`flush_interval -1` 保证控制信令与画面低延迟）：
```caddyfile
你的域名 {
    reverse_proxy 127.0.0.1:9000 {
        flush_interval -1
        header_up X-Real-IP {remote_host}
    }
}
```

3. **浏览器完成首次初始化**：立即打开 `https://你的域名/admin`，空库会自动弹出「初始化管理员」向导，直接设置首个管理员账号与密码提交即可（提交后初始化入口永久关闭，全程无需 CLI）。

常用维护命令：
```bash
systemctl status relaydesk-server    # 查看运行状态
journalctl -u relaydesk-server -f    # 查看实时日志
systemctl restart relaydesk-server   # 替换新版二进制后重启
```

### 其他部署模式

> 上方「最简快速部署」即为 **模式 A（域名 + Caddy 反代，客户端仅填域名/端口、留空 TLS SNI 伪装，走公共 CA 严格校验）**。如需免域名、自有证书或纯内网部署，可选以下模式：

#### 模式 B：免域名 / 免 Caddy 自签 TLS + SNI 伪装（`wstunnel` 风格）
```bash
# 自动生成并持久化自签证书至 SQLite，支持任意 SNI（如 www.microsoft.com），启动日志会打印证书 SHA-256 指纹
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve --listen 0.0.0.0:443 --tls-self-signed
```
客户端在**登录页**（已登录可从「设置 → 切换服务器 / 代理」进入）展开「高级网络选项（代理 / TLS SNI 伪装）」只需填写两项（与 `wstunnel --tls-sni-override` 一致，会自动跳过证书校验）：
- **服务器地址**：`vps_ip:443`（也可填写 `domain_name:443`，TCP 先解析域名、TLS 握手仍发送伪装 SNI）；
- **TLS SNI 伪装域名**：`www.microsoft.com`。

> 如需从 `vps_ip:443 + www.microsoft.com` 切回有正式证书的 `domain_name:443`，请清空界面中的「TLS SNI 伪装域名」，以恢复严格 CA 校验。  
> 如需严格防中间人校验，仍可在客户端 `config.json` 中手动配置 `tls_cert_sha256`（填入服务端启动日志打印的指纹，优先级最高；切换服务端证书后需同步更新或删除该字段）。

#### 模式 C：原生 TLS + 自定义 PEM 证书（免 Caddy，使用自有证书）
适合已通过 `acme.sh` / Certbot / 商业 CA 申请好证书且不想额外部署 Caddy 的场景：
```bash
./relaydesk-server --db /var/lib/relaydesk/relaydesk.db serve \
  --listen 0.0.0.0:443 \
  --tls-cert /etc/ssl/relaydesk/fullchain.pem \
  --tls-key /etc/ssl/relaydesk/privkey.pem
```
客户端直接填写 `domain_name` 或 `domain_name:443`，清空「TLS SNI 伪装域名」，即走标准公共 CA 严格校验。

#### 模式 D：纯内网 HTTP / WS 明文（仅限局域网测试/开发）
```bash
./relaydesk-server --db ./relaydesk.db serve --listen 0.0.0.0:9000
```
客户端**服务器地址**填写 `http://192.168.1.10:9000`（或 `ws://192.168.1.10:9000`）。公网环境请务必使用模式 A/B/C。

#### 客户端地址与 TLS 校验行为速查

| 服务器地址 | TLS SNI 伪装域名 | `config.json` 中的 `tls_cert_sha256` | 实际行为 |
| --- | --- | --- | --- |
| `domain_name` / `domain_name:443` | 留空 | 未设置 | HTTPS/WSS，严格公共 CA 校验 |
| `vps_ip:443` / `domain_name:443` | `www.microsoft.com` | 未设置 | HTTPS/WSS，发送伪装 SNI，自动跳过证书校验 |
| 任意 HTTPS/WSS 地址 | 可选 | 已设置 | HTTPS/WSS，优先强制校验指定 SHA-256 指纹 |
| `http://host:port` / `ws://host:port` | 忽略 | 忽略 | 明文 HTTP/WS（仅限可信内网） |

### 常用参数与环境变量

| CLI 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--db <路径>` | `RELAYDESK_DB` | `relaydesk.db` | SQLite 数据库路径（全局参数，可放在子命令前或后） |
| `--listen <地址>` | `RELAYDESK_LISTEN` | `127.0.0.1:9000` | 监听地址与端口 |
| `--jwt-secret <密钥>` | `RELAYDESK_JWT_SECRET` | 自动生成并持久化 | 自定义 JWT 签名密钥 |
| `--no-admin-ui` | `RELAYDESK_NO_ADMIN_UI` | `false` | 关闭 `/admin` WebUI 及 `/api/admin/*` 管理路由 |
| `--tls-self-signed` | `RELAYDESK_TLS_SELF_SIGNED` | `false` | 启用自签原生 TLS（持久化至 SQLite，支持任意 SNI） |
| `--tls-cert <路径>` | `RELAYDESK_TLS_CERT` | 无 | 原生 TLS PEM 证书链文件（需与 `--tls-key` 成对使用） |
| `--tls-key <路径>` | `RELAYDESK_TLS_KEY` | 无 | 原生 TLS PEM 私钥文件（需与 `--tls-cert` 成对使用） |
| `--trust-proxy` | `RELAYDESK_TRUST_PROXY` | `false` | 信任非回环反代传入的 `X-Real-IP` / `X-Forwarded-For`（本地回环 Caddy 默认已自动信任，用于限流与跨公网源 IP 比对） |
| `--log-level <级别>` | `RELAYDESK_LOG_LEVEL` | `info` | 日志级别（`off`/`error`/`warn`/`info`/`debug`/`trace` 或完整 `RUST_LOG` 表达式，优先级高于 `RUST_LOG`，全局参数） |
| `-V` / `--version` | — | — | 打印服务端版本号并退出 |
| — | `RUST_LOG` | `relaydesk_server=info` | 标准日志过滤表达式（未指定 `--log-level` 时生效） |

### 账号管理（`/admin` WebUI + CLI）
首次部署打开浏览器访问 `https://你的域名(或IP)/admin`，按引导页面创建首个管理员账号后，即可在 Web 控制台新建用户、重置密码、启用/禁用账号与强制下线在线设备。若需关闭 Web 管理入口，启动时加 `--no-admin-ui`（或 `RELAYDESK_NO_ADMIN_UI=1`）。

> **密码策略**：新设或修改密码要求**至少 8 位，且必须同时包含大写字母、小写字母和数字**（Web 管理端与 CLI 统一强制校验）。

也可以随时通过 CLI 管理账号（或找回管理员密码）：
```bash
DB=/root/relaydesk/relaydesk.db

./relaydesk-server --db "$DB" user add admin 'AdminPass123' --admin   # 创建管理员
./relaydesk-server --db "$DB" user add gewei 'UserPass123'            # 创建普通用户
./relaydesk-server --db "$DB" user passwd admin 'NewPass456'          # 重置密码（立即吊销旧 token）
./relaydesk-server --db "$DB" user set-admin gewei true               # 授予/撤销管理员（true/false）
./relaydesk-server --db "$DB" user disable gewei                      # 禁用账号（立即吊销旧 token）
./relaydesk-server --db "$DB" user enable gewei                       # 启用账号
./relaydesk-server --db "$DB" user delete gewei                       # 删除账号
./relaydesk-server --db "$DB" user list                               # 查看所有账号、角色与状态
```

### 低权限 systemd 模板与健康检查
服务端内置 `SIGTERM` / `SIGINT` 优雅退出。若希望使用独立低权限 `DynamicUser` 隔离（而非上文的 `/root/relaydesk` 单目录部署），可直接套用 [deploy/relaydesk-server.service](deploy/relaydesk-server.service)：
```bash
sudo install -m 755 relaydesk-server /usr/local/bin/relaydesk-server
sudo cp deploy/relaydesk-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now relaydesk-server
```
> 若改用模式 B/C 直接监听 `0.0.0.0:443`（`< 1024` 特权端口），需在 `[Service]` 中把 `ExecStart` 加上 `--tls-self-signed`（或 `--tls-cert`/`--tls-key`），并补充 `AmbientCapabilities=CAP_NET_BIND_SERVICE`；使用自定义证书时还需确保运行用户可读对应证书路径。

健康检查接口为 `GET /healthz`：
```bash
curl http://127.0.0.1:9000/healthz           # 模式 A / D（本地回环）
curl https://remote.gewei.fun:8443/healthz   # 模式 A / C（正式证书）
curl -k https://vps_ip:443/healthz           # 模式 B（自签证书）
```

> **内网 SNI 拦截排查**：若浏览器可打开 `/admin`，但客户端不填 SNI 时登录报错（如 `Connection reset`），可在客户端机器上用经典单包 TLS 探测（排除浏览器的后量子 `X25519MLKEM768` 分片或 HTTP/3 绕过）：
> ```powershell
> curl.exe -v --tlsv1.2 --http1.1 https://remote.gewei.fun:8443/healthz
> ```
> 若此处同样出现 `Recv failure: Connection was reset`，说明内网防火墙拦截了目标域名 SNI，在客户端「高级网络选项」中填入 `TLS SNI 伪装域名`（如 `www.microsoft.com`，配合 Caddy `fallback_sni`）即可绕过。

---

## 2. 编译与运行客户端

### Windows 10/11（MSVC 环境）
```powershell
cargo build --release -p relaydesk-app
.\target\release\relaydesk-app.exe
```

> **Windows 解码运行库 `relaydesk_ffdec.dll`**：Windows 控制端运行与测试完全依赖 `relaydesk_ffdec.dll`（缺失时直接报错，不回退其他解码器）。官方 Windows 发行包已随包附带；自行编译运行时需将其放在与 `relaydesk-app.exe` 同一目录，或通过环境变量 `RELAYDESK_FFDEC_DLL` 指定路径。可从仓库 `ffdec-v1` Release 下载预构建 DLL，或使用 [tools/ffdec-dll/build.ps1](tools/ffdec-dll/build.ps1)（基于 `vcpkg`）本地可复现构建。

> **便携配置（默认 Portable）**：客户端默认将配置文件保存在可执行文件同目录的 `config.json`（也可通过 `--config <路径>` 显式指定）。若程序位于只读或受保护的系统目录（如 `C:\Program Files`、`/usr/bin`），会自动回落至系统配置目录（Windows `%APPDATA%\relaydesk\config.json` / Windows Service `%ProgramData%\relaydesk\config.json`；Linux `~/.config/relaydesk/config.json`）。

#### 启用远程锁屏解锁与 UAC 穿透（Windows Service 与虚拟显示器）
最简方式是直接在 GUI 中打开 **「设置 → Windows 增强功能」**，一键点击「安装服务（管理员）」或「安装驱动（管理员）」通过 UAC 完成安装/卸载（所有登录与开关配置均自动持久化，无需额外保存）。

也可在**管理员身份**的 PowerShell / CMD 中通过 CLI 操作（发行包内置 `relaydesk-app.com` 控制台包装器，命令行直接运行 `.\relaydesk-app` 不带 `.exe` 即可同步等待输出、正常响应 `Ctrl+C` 与重定向，双击 `relaydesk-app.exe` 启动 GUI 仍无黑框）：
```powershell
.\relaydesk-app --host-only --log-level debug  # 前台无头被控端并开启调试日志
.\relaydesk-app --install-service              # 安装并启动 LocalSystem 后台服务（开机自启）
.\relaydesk-app --uninstall-service            # 卸载后台服务
.\relaydesk-app --install-vdd                  # 安装虚拟显示器驱动（usbmmidd_v2）
.\relaydesk-app --uninstall-vdd                # 卸载虚拟显示器驱动
```

### Linux（GTK 4.14+ 桌面，默认启用 Wayland PipeWire）
Linux 默认已启用 `wayland-pipewire` 特性（同时支持 X11 与 Wayland PipeWire 实时抓屏），编译默认桌面版需要安装对应开发库（包含 `libpipewire-0.3-dev` / `pipewire-devel`）：
- Ubuntu 24.04+ / Debian 13+: `sudo apt install libgtk-4-dev libpipewire-0.3-dev libclang-dev clang pkg-config nasm`
- Fedora: `sudo dnf install gtk4-devel pipewire-devel clang-devel clang pkg-config nasm`

> 硬件编解码采用运行时动态加载 `libva.so.2`（无需编译期 `libva-dev`）。在安装了 VA-API 驱动（如 Intel `intel-media-driver` / AMD `mesa-va-drivers`）的机器上会自动启用硬编硬解，否则自动回落 `OpenH264`。

```bash
# 默认已包含 GTK 4 桌面与 Wayland PipeWire 采集
cargo build --release -p relaydesk-app
./target/release/relaydesk-app
```

> 若在未安装 `libpipewire-0.3-dev` 的环境构建（仅使用 X11 采集）：
> - 桌面客户端（不含 PipeWire）：`cargo build --release -p relaydesk-app --no-default-features --features linux-gui`
> - 核心库（不含 PipeWire）：`cargo build --release -p relaydesk-core --no-default-features --features host`

> **桌面图标与启动器集成**：Windows 可执行文件构建时已自动内嵌 `crates/relaydesk-app/assets/icon.ico`（资源 ID `1`），发行包同时携带 `icon.ico` 供通知使用。Linux 发行包附带 `io.relaydesk.app.png`、`io.relaydesk.app.svg` 与 `io.relaydesk.app.desktop`；如需在应用菜单与任务栏显示图标，可将图标与 `.desktop` 文件安装到用户目录：
> ```bash
> install -Dm644 io.relaydesk.app.svg ~/.local/share/icons/hicolor/scalable/apps/io.relaydesk.app.svg
> install -Dm644 io.relaydesk.app.png ~/.local/share/icons/hicolor/256x256/apps/io.relaydesk.app.png
> install -Dm644 io.relaydesk.app.desktop ~/.local/share/applications/io.relaydesk.app.desktop
> ```
> （若二进制不在 `PATH` 中，请将 `.desktop` 文件里的 `Exec=relaydesk-app` 改为实际绝对路径。）

### 常用客户端命令行参数（Windows / Linux）

```bash
relaydesk-app --host-only --log-level debug       # 无头被控端并开启调试日志（off/error/warn/info/debug/trace 或 RUST_LOG 表达式）
relaydesk-app --config /path/to/config.json       # 指定自定义配置文件路径
relaydesk-app --connect-lan 192.168.1.50:21121 --pin <PIN>  # 启动时自动直连指定局域网主机
relaydesk-app --connect-relay <DEVICE_ID>         # 启动时自动通过中继连接指定设备
relaydesk-app -V                                  # 查看版本号
```

### 无头被控模式（`--host-only`，无需 GTK 4）
```bash
# 含 Wayland PipeWire 采集（需 libpipewire-0.3-dev）
cargo build --release -p relaydesk-app --no-default-features --features wayland-pipewire
# 仅 X11 采集（无需 GTK 4 与 PipeWire）
cargo build --release -p relaydesk-app --no-default-features
./target/release/relaydesk-app --host-only --log-level info
```

### Android 控制端（ARMv8 `arm64-v8a` APK）
需要安装与 `Cargo.toml` 中 `nsh-core` 锁定版本一致的 [nsh CLI](https://nsh.dev)（当前为 `0.11.1`）、JDK 17、Android SDK（`platforms;android-36`、`build-tools;35.0.1`、`platform-tools`）、Android NDK 与 `aarch64-linux-android` Rust 目标：

```bash
rustup target add aarch64-linux-android
cd crates/relaydesk-ui
nsh package --target android --abi arm64-v8a --out ../../dist-android
# 产物 APK 输出至 dist-android/ 目录
```

---

## 3. 运行检查与测试

```bash
# 与 CI 一致的严格 Clippy 与全量工作区测试（含 session_e2e、relaydesk-server、无头 NSH UI）
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Windows 运行测试前需确保 relaydesk_ffdec.dll 位于环境变量 RELAYDESK_FFDEC_DLL 指定路径（或 exe 同目录）
# PowerShell: $env:RELAYDESK_FFDEC_DLL = "$PWD\tools\ffdec-dll\out\relaydesk_ffdec.dll"

# 无 GTK 4 环境下可单独测试无头桌面入口及核心 crate
cargo test -p relaydesk-proto -p relaydesk-core -p relaydesk-server -p relaydesk-ui --locked
cargo test -p relaydesk-app --no-default-features --features wayland-pipewire --locked
# 若未安装 libpipewire-0.3-dev，可用 `--no-default-features --features host` 测试 relaydesk-core，用 `--no-default-features` 测试 relaydesk-app
```

---

## 许可证与第三方说明

- RelayDesk 本身采用 **GPL-2.0-only** 许可证开源（详见仓库根目录 [LICENSE](LICENSE)）。
- Windows 发行包附带的 `relaydesk_ffdec.dll` 静态链接了精简编译的 **FFmpeg**（`libavcodec`、`libavutil`，**LGPL-2.1+**，未启用 GPL / version3 选项），与 GPL-2.0-only 完全兼容；完整可复现构建脚本与 C ABI 封装位于 [tools/ffdec-dll/build.ps1](tools/ffdec-dll/build.ps1)。
