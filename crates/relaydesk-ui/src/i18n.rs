use relaydesk_core::{
    codec::CodecPreference, config::UiLanguage, transport::TransportKind, viewer::QualityPreset,
};

/// Lightweight bilingual UI copy helper (Simplified Chinese default + English).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tr(pub UiLanguage);

impl Tr {
    #[inline]
    pub const fn is_zh(self) -> bool {
        matches!(self.0, UiLanguage::Zh)
    }

    #[inline]
    pub const fn pick(self, zh: &'static str, en: &'static str) -> &'static str {
        if self.is_zh() { zh } else { en }
    }

    // ---- Top bar & navigation ----
    pub const fn tab_devices(self) -> &'static str {
        self.pick("设备列表", "Devices")
    }
    pub const fn settings(self) -> &'static str {
        self.pick("设置", "Settings")
    }
    pub const fn sign_in(self) -> &'static str {
        self.pick("登录服务器", "Sign In")
    }
    pub const fn sign_out(self) -> &'static str {
        self.pick("退出登录", "Sign Out")
    }
    pub const fn close(self) -> &'static str {
        self.pick("关闭", "Close")
    }

    // ---- Onboarding / Login Card ----
    pub const fn welcome_subtitle(self) -> &'static str {
        self.pick(
            "连接你的中继服务器，跨内网远程控制 Windows 与 Linux 设备",
            "Connect to your relay server to control Windows & Linux devices anywhere",
        )
    }
    pub const fn server_address(self) -> &'static str {
        self.pick("服务器地址", "Server Address")
    }
    pub const fn server_placeholder(self) -> &'static str {
        self.pick(
            "例如 remote.gewei.fun 或 https://域名:8443",
            "e.g. remote.gewei.fun or https://host:8443",
        )
    }
    pub const fn username(self) -> &'static str {
        self.pick("用户名", "Username")
    }
    pub const fn password(self) -> &'static str {
        self.pick("密码", "Password")
    }
    pub const fn http_proxy(self) -> &'static str {
        self.pick("HTTP 代理（可选）", "HTTP Proxy (Optional)")
    }
    pub const fn http_proxy_placeholder(self) -> &'static str {
        self.pick("如 http://127.0.0.1:1080", "e.g. http://127.0.0.1:1080")
    }
    pub const fn advanced_network(self) -> &'static str {
        self.pick("高级网络选项（代理）", "Advanced Network (Proxy)")
    }
    pub const fn sign_in_action(self) -> &'static str {
        self.pick("登录并连接", "Sign In")
    }
    pub const fn signing_in(self) -> &'static str {
        self.pick("正在登录...", "Signing in...")
    }
    pub const fn use_lan_only(self) -> &'static str {
        self.pick("暂不登录，仅使用局域网直连", "Skip sign-in, use LAN Direct only")
    }
    pub const fn back_to_sign_in(self) -> &'static str {
        self.pick("登录中继账号", "Sign In to Relay")
    }

    // ---- This PC / Host Hero Card (Desktop only) ----
    pub const fn allow_remote_control(self) -> &'static str {
        self.pick("允许远程控制", "Allow Remote Control")
    }
    pub const fn service_active_badge(self) -> &'static str {
        self.pick(
            "系统服务运行中 · 支持锁屏与 UAC",
            "Windows Service Active · Lock/UAC Ready",
        )
    }
    pub const fn host_running_online(self) -> &'static str {
        self.pick("可被远程控制 · 中继已在线", "Ready · Relay Online")
    }
    pub const fn host_running_lan_only(self) -> &'static str {
        self.pick("可被局域网控制 · 未连中继", "Ready · LAN Only")
    }
    pub const fn host_stopped(self) -> &'static str {
        self.pick("未开启远程控制", "Remote Control Off")
    }
    pub const fn lan_address_label(self) -> &'static str {
        self.pick("局域网地址", "LAN Address")
    }
    pub const fn no_lan_pin_cta(self) -> &'static str {
        self.pick("未设局域网 PIN · 点此设置", "No LAN PIN · Set Now")
    }
    pub const fn copy(self) -> &'static str {
        self.pick("复制", "Copy")
    }
    pub const fn copied(self) -> &'static str {
        self.pick("已复制", "Copied")
    }
    pub fn active_sessions_count(self, n: usize) -> String {
        if self.is_zh() {
            format!("当前 {n} 个接入")
        } else {
            format!("{n} active")
        }
    }

    // ---- Device Dashboard ----
    pub const fn search_placeholder(self) -> &'static str {
        self.pick(
            "搜索设备名称、系统或局域网 IP...",
            "Search device name, OS, or LAN IP...",
        )
    }
    pub const fn refresh(self) -> &'static str {
        self.pick("刷新", "Refresh")
    }
    pub const fn scan_lan(self) -> &'static str {
        self.pick("扫描局域网", "Scan LAN")
    }
    pub const fn direct_connect_btn(self) -> &'static str {
        self.pick("局域网直连", "Direct IP")
    }
    pub const fn connect(self) -> &'static str {
        self.pick("连接", "Connect")
    }
    pub const fn switch_to_tab(self) -> &'static str {
        self.pick("切换窗口", "Switch")
    }
    pub const fn this_pc_badge(self) -> &'static str {
        self.pick("本机", "This PC")
    }
    pub const fn section_recent_favorites(self) -> &'static str {
        self.pick("收藏与最近使用", "Favorites & Recent")
    }
    pub const fn section_my_devices(self) -> &'static str {
        self.pick("我的在线设备", "My Online Devices")
    }
    pub const fn section_lan_devices(self) -> &'static str {
        self.pick("局域网发现的设备", "Discovered on Local Network")
    }
    pub const fn direct_ip_placeholder(self) -> &'static str {
        self.pick(
            "输入对方 IP:端口（如 192.168.1.50:21121）",
            "Target IP:Port (e.g. 192.168.1.50:21121)",
        )
    }
    pub const fn direct_pin_placeholder(self) -> &'static str {
        self.pick("输入对方 PIN 码", "Host PIN")
    }
    pub const fn connect_now(self) -> &'static str {
        self.pick("立即连接", "Connect")
    }
    pub const fn badge_online(self) -> &'static str {
        self.pick("在线", "Online")
    }
    pub const fn badge_offline(self) -> &'static str {
        self.pick("离线", "Offline")
    }
    pub const fn badge_lan(self) -> &'static str {
        self.pick("局域网", "LAN")
    }
    pub const fn badge_relay(self) -> &'static str {
        self.pick("中继", "Relay")
    }
    pub const fn badge_pin_unset(self) -> &'static str {
        self.pick("未设 PIN", "No PIN")
    }
    pub const fn badge_pin_needed(self) -> &'static str {
        self.pick("需 PIN", "PIN Req")
    }
    pub const fn badge_pin_saved(self) -> &'static str {
        self.pick("已保存 PIN", "PIN Saved")
    }
    pub const fn empty_devices_title(self) -> &'static str {
        self.pick("暂无在线设备", "No Online Devices Yet")
    }
    pub const fn empty_devices_hint(self) -> &'static str {
        self.pick(
            "在另一台电脑打开 RelayDesk 并登录同一账号，开启「允许远程控制」后点击刷新即可连接。",
            "Sign in with the same account on another computer, turn on Allow Remote Control, and tap Refresh.",
        )
    }
    pub const fn empty_lan_hint(self) -> &'static str {
        self.pick(
            "局域网模式：点击「扫描局域网」自动发现同网段设备，或点击「局域网直连」输入 IP 连接。",
            "LAN Mode: Tap Scan LAN to discover peers on your Wi-Fi, or tap Direct IP to connect manually.",
        )
    }
    pub const fn no_search_matches(self) -> &'static str {
        self.pick("没有匹配搜索条件的设备", "No devices match your search")
    }

    // ---- Settings Drawer ----
    pub const fn settings_title(self) -> &'static str {
        self.pick("应用设置", "Settings")
    }
    pub const fn group_device(self) -> &'static str {
        self.pick("本机与访问安全", "This Device & Access")
    }
    pub const fn device_name_label(self) -> &'static str {
        self.pick("本机显示名称", "Device Name")
    }
    pub const fn device_name_placeholder(self) -> &'static str {
        self.pick("如：办公室 Win10", "e.g. Office Win10")
    }
    pub const fn lan_pin_label(self) -> &'static str {
        self.pick("局域网直连 PIN 码（可选）", "LAN Direct PIN (Optional)")
    }
    pub const fn lan_pin_placeholder(self) -> &'static str {
        self.pick(
            "留空则仅允许已登录账号访问",
            "Optional PIN for zero-relay LAN access",
        )
    }
    pub const fn save_settings(self) -> &'static str {
        self.pick("保存设置", "Save Settings")
    }
    pub const fn group_server(self) -> &'static str {
        self.pick("中继服务器与账号", "Relay Server & Account")
    }
    pub fn signed_in_as(self, user: &str, host: &str) -> String {
        if self.is_zh() {
            format!("已登录：{user}（{host}）")
        } else {
            format!("Signed in as {user} ({host})")
        }
    }
    pub const fn not_signed_in(self) -> &'static str {
        self.pick("当前未登录中继服务器", "Not signed in to a relay server")
    }
    pub const fn group_video_system(self) -> &'static str {
        self.pick("画质与外观", "Video & Appearance")
    }
    pub const fn codec_label(self) -> &'static str {
        self.pick("H.264 编解码策略", "H.264 Video Codec")
    }
    pub const fn close_to_tray(self) -> &'static str {
        self.pick("关闭窗口时最小化到系统托盘", "Minimize to tray on close")
    }
    pub const fn appearance_dark(self) -> &'static str {
        self.pick("深色外观", "Dark Appearance")
    }
    pub const fn language_label(self) -> &'static str {
        self.pick("界面语言", "Language")
    }
    pub const fn group_windows_service(self) -> &'static str {
        self.pick("Windows 后台服务（锁屏 / UAC）", "Windows Background Service")
    }
    pub const fn windows_service_desc(self) -> &'static str {
        self.pick(
            "安装系统服务后，支持开机自启、远程锁屏解锁与管理员 UAC 弹窗操作。",
            "Run as a system service to unlock Windows lock screen and control UAC prompts.",
        )
    }
    pub const fn install_service(self) -> &'static str {
        self.pick("安装服务 (管理员)", "Install Service (UAC)")
    }
    pub const fn uninstall_service(self) -> &'static str {
        self.pick("卸载服务 (管理员)", "Uninstall Service (UAC)")
    }
    pub const fn check_status(self) -> &'static str {
        self.pick("刷新状态", "Check")
    }
    pub const fn privacy_blackout_label(self) -> &'static str {
        self.pick(
            "被控时黑屏防偷窥（不锁屏）",
            "Black out screen when controlled",
        )
    }
    pub const fn privacy_blackout_desc(self) -> &'static str {
        self.pick(
            "有远程接入时隐藏本机显示器内容，不影响远程画面，断开自动恢复。",
            "Hides local monitor output while remotely controlled without locking; restores on disconnect.",
        )
    }
    pub const fn group_windows_vdd(self) -> &'static str {
        self.pick(
            "Windows 虚拟显示器（无头 / 2K）",
            "Windows Virtual Display (Headless / 2K)",
        )
    }
    pub const fn windows_vdd_desc(self) -> &'static str {
        self.pick(
            "无物理显示器时启用虚拟屏，解锁 DXGI 硬件采集与 1080P/2K/4K 分辨率。",
            "Creates a virtual monitor on headless hosts to unlock DXGI capture and 1080p/2K/4K modes.",
        )
    }
    pub const fn auto_vdd_label(self) -> &'static str {
        self.pick(
            "无头主机连接时自动插入虚拟屏",
            "Auto-plug virtual monitor when headless",
        )
    }
    pub const fn install_vdd(self) -> &'static str {
        self.pick("安装驱动 (UAC)", "Install Driver (UAC)")
    }
    pub const fn uninstall_vdd(self) -> &'static str {
        self.pick("卸载驱动 (UAC)", "Uninstall Driver (UAC)")
    }
    pub const fn add_vdd(self) -> &'static str {
        self.pick("添加虚拟屏", "Add Display")
    }
    pub const fn remove_vdd(self) -> &'static str {
        self.pick("移除虚拟屏", "Remove Display")
    }

    // ---- Remote Viewer Toolbar & Overlays ----
    pub const fn connecting(self) -> &'static str {
        self.pick("正在连接...", "Connecting...")
    }
    pub const fn viewer_fit(self) -> &'static str {
        self.pick("适应", "Fit")
    }
    pub const fn viewer_original(self) -> &'static str {
        self.pick("1:1", "1:1")
    }
    pub const fn viewer_keys(self) -> &'static str {
        self.pick("快捷键", "Keys")
    }
    pub const fn viewer_terminal(self) -> &'static str {
        self.pick("终端", "Term")
    }
    pub const fn viewer_tunnels(self) -> &'static str {
        self.pick("隧道", "Tunnel")
    }
    pub const fn viewer_files(self) -> &'static str {
        self.pick("文件", "Files")
    }
    pub const fn viewer_fullscreen(self, is_full: bool) -> &'static str {
        if is_full {
            self.pick("退出全屏", "Exit Full")
        } else {
            self.pick("全屏", "Full")
        }
    }
    pub const fn viewer_keyframe(self) -> &'static str {
        self.pick("刷新画面", "Keyframe")
    }
    pub const fn viewer_disconnect(self) -> &'static str {
        self.pick("断开", "Disconnect")
    }
    pub const fn viewer_collapse(self) -> &'static str {
        self.pick("收起", "Hide")
    }
    pub const fn viewer_expand_toolbar(self) -> &'static str {
        self.pick("展开工具栏", "Toolbar")
    }
    pub const fn resolution_title(self) -> &'static str {
        self.pick("远端分辨率", "Remote Resolution")
    }
    pub fn resolution_match_local(self, w: u32, h: u32) -> String {
        if self.is_zh() {
            format!("适配本机屏幕 ({w}×{h})")
        } else {
            format!("Match Local ({w}×{h})")
        }
    }
    pub fn resolution_restore(self, w: u32, h: u32) -> String {
        if self.is_zh() {
            format!("恢复初始 ({w}×{h})")
        } else {
            format!("Restore ({w}×{h})")
        }
    }
    pub const fn resolution_headless_hint(self) -> &'static str {
        self.pick(
            "远端未连接物理显示器且显卡驱动未暴露更高模式。如需 1080P/2K，请在远端安装虚拟显示器驱动或插入 HDMI 欺骗器。",
            "Remote host has no physical monitor and exposes no higher GPU mode. Install the Virtual Display Driver on the host to unlock 1080p/2K.",
        )
    }
    pub const fn conn_info_title(self) -> &'static str {
        self.pick("连接详情", "Connection Details")
    }
    pub const fn conn_transport(self) -> &'static str {
        self.pick("传输通道", "Transport")
    }
    pub const fn conn_decoder(self) -> &'static str {
        self.pick("解码后端", "Decoder")
    }
    pub const fn conn_resolution(self) -> &'static str {
        self.pick("画面分辨率", "Resolution")
    }
    pub const fn conn_fps_rtt(self) -> &'static str {
        self.pick("帧率 / 延迟", "FPS / Latency")
    }
    pub const fn conn_bitrate(self) -> &'static str {
        self.pick("实时码率", "Bitrate")
    }
    pub fn monitor_label(self, idx: u32) -> String {
        if self.is_zh() {
            format!("屏{}", idx + 1)
        } else {
            format!("M{}", idx + 1)
        }
    }

    // ---- Shortcuts & Mobile Controls ----
    pub const fn send_shortcut(self) -> &'static str {
        self.pick("快捷键：", "Shortcuts:")
    }
    pub const fn shortcut_taskmgr(self) -> &'static str {
        self.pick("任务管理器", "TaskMgr")
    }
    pub const fn shortcut_prtsc(self) -> &'static str {
        self.pick("截屏", "PrtSc")
    }
    pub const fn grab_system_keys(self) -> &'static str {
        self.pick("捕获 Win / Alt+Tab", "Capture Win / Alt+Tab")
    }
    pub const fn touch_direct(self) -> &'static str {
        self.pick("触控", "Touch")
    }
    pub const fn touch_trackpad(self) -> &'static str {
        self.pick("触控板", "Trackpad")
    }
    pub const fn mobile_keyboard(self) -> &'static str {
        self.pick("键盘", "Keys")
    }
    pub const fn mobile_ime_placeholder(self) -> &'static str {
        self.pick("输入文字发送至远端（回车提交）...", "Type text to send to remote...")
    }
    pub const fn send_btn(self) -> &'static str {
        self.pick("发送", "Send")
    }
    pub const fn send_clipboard(self) -> &'static str {
        self.pick("发送剪贴板", "Send Clip")
    }

    // ---- Terminal & Tunnels ----
    pub const fn terminal_title(self) -> &'static str {
        self.pick("远程终端 (PTY)", "Remote Terminal (PTY)")
    }
    pub const fn terminal_full(self, full: bool) -> &'static str {
        if full {
            self.pick("分屏模式", "Split View")
        } else {
            self.pick("全屏终端", "Full Term")
        }
    }
    pub const fn terminal_restart(self) -> &'static str {
        self.pick("重连终端", "Restart")
    }
    pub const fn tunnels_title(self) -> &'static str {
        self.pick("TCP 端口转发隧道", "TCP Port Tunnels")
    }
    pub const fn tunnel_add(self) -> &'static str {
        self.pick("添加隧道", "Add Tunnel")
    }
    pub const fn tunnel_empty(self) -> &'static str {
        self.pick(
            "暂无转发规则。例如将本机 18080 映射到远端 127.0.0.1:8080。",
            "No active tunnels. Forward e.g. local 18080 -> remote 127.0.0.1:8080.",
        )
    }

    // ---- File Transfer Drawer ----
    pub const fn remote_files_title(self) -> &'static str {
        self.pick("远端文件", "Remote Files")
    }
    pub const fn upload_files(self) -> &'static str {
        self.pick("传文件", "Upload")
    }
    pub const fn upload_folder(self) -> &'static str {
        self.pick("传目录", "Folder")
    }
    pub const fn new_folder_placeholder(self) -> &'static str {
        self.pick("新建文件夹名称...", "New folder name...")
    }
    pub const fn create_folder(self) -> &'static str {
        self.pick("新建", "New")
    }
    pub const fn download(self) -> &'static str {
        self.pick("下载", "DL")
    }
    pub const fn rename(self) -> &'static str {
        self.pick("重命名", "Rename")
    }
    pub const fn delete(self) -> &'static str {
        self.pick("删除", "Del")
    }
    pub const fn confirm_delete(self) -> &'static str {
        self.pick("确认删除", "Confirm")
    }
    pub const fn cancel(self) -> &'static str {
        self.pick("取消", "Cancel")
    }
    pub const fn loading(self) -> &'static str {
        self.pick("正在加载...", "Loading...")
    }
    pub const fn empty_folder(self) -> &'static str {
        self.pick("此文件夹为空", "This folder is empty")
    }
    pub const fn transfers_title(self) -> &'static str {
        self.pick("传输任务", "Transfers")
    }
    pub const fn transfer_done(self) -> &'static str {
        self.pick("已完成", "Done")
    }
    pub const fn transfer_failed(self) -> &'static str {
        self.pick("失败", "Failed")
    }

    // ---- Reconnecting ----
    pub fn reconnecting_banner(self, attempt: u32, delay_secs: u64, reason: &str) -> String {
        if self.is_zh() {
            format!("连接已断开（{reason}）— {delay_secs} 秒后进行第 {attempt} 次自动重连...")
        } else {
            format!("Connection lost ({reason}) — retry #{attempt} in {delay_secs}s...")
        }
    }
    pub const fn reconnect_now(self) -> &'static str {
        self.pick("立即重连", "Reconnect Now")
    }

    // ---- Domain formatters ----
    pub fn codec_label_value(self, pref: CodecPreference) -> &'static str {
        match pref {
            CodecPreference::Auto => self.pick("自动（优先硬解）", "Auto (HW -> SW)"),
            CodecPreference::SoftwareOnly => self.pick("仅软件 (OpenH264)", "Software (OpenH264)"),
            CodecPreference::HardwareOnly => self.pick("仅硬件加速", "Hardware Only"),
        }
    }

    pub fn quality_short(self, preset: QualityPreset) -> &'static str {
        match preset {
            QualityPreset::AutoAbr => self.pick("自动", "Auto"),
            QualityPreset::Smooth => self.pick("流畅", "Smooth"),
            QualityPreset::Balanced => self.pick("均衡", "Balanced"),
            QualityPreset::High => self.pick("高清", "High"),
        }
    }

    pub fn transport_label(self, kind: Option<TransportKind>) -> &'static str {
        match kind {
            Some(TransportKind::LanDirect) => self.pick("局域网直连", "LAN Direct"),
            Some(TransportKind::RelayWss) => self.pick("WSS 中继", "WSS Relay"),
            None => self.connecting(),
        }
    }

    pub fn format_os(self, os: &str) -> String {
        match os.trim().to_ascii_lowercase().as_str() {
            "windows" | "win32" | "win" => "Windows".to_string(),
            "linux" => "Linux".to_string(),
            "macos" | "darwin" => "macOS".to_string(),
            "android" => "Android".to_string(),
            "" => self.pick("未知系统", "Unknown OS").to_string(),
            other => other.to_string(),
        }
    }

    pub fn format_device_lan_summary(self, os: &str, lan_addrs: &[String]) -> String {
        let os_str = self.format_os(os);
        if let Some(first) = lan_addrs.first() {
            if lan_addrs.len() > 1 {
                if self.is_zh() {
                    format!("{os_str} · 局域网 {first} 等 {} 个地址", lan_addrs.len())
                } else {
                    format!("{os_str} · LAN {first} (+{})", lan_addrs.len() - 1)
                }
            } else if self.is_zh() {
                format!("{os_str} · 局域网 {first}")
            } else {
                format!("{os_str} · LAN {first}")
            }
        } else if self.is_zh() {
            format!("{os_str} · 通过中继在线")
        } else {
            format!("{os_str} · Online via Relay")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_os_and_lan_addresses_without_debug_brackets() {
        let zh = Tr(UiLanguage::Zh);
        let en = Tr(UiLanguage::En);

        let single = zh.format_device_lan_summary("windows", &["192.168.1.10:21121".into()]);
        assert_eq!(single, "Windows · 局域网 192.168.1.10:21121");
        assert!(!single.contains('['));

        let multi = en.format_device_lan_summary(
            "linux",
            &["192.168.1.20:21121".into(), "10.0.0.5:21121".into()],
        );
        assert_eq!(multi, "Linux · LAN 192.168.1.20:21121 (+1)");

        let relay_only = zh.format_device_lan_summary("", &[]);
        assert_eq!(relay_only, "未知系统 · 通过中继在线");
    }
}
