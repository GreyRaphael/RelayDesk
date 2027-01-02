use relaydesk_core::{
    codec::{
        CodecPreference, HostEncodeMode, LocalDecodeCaps, LocalEncodeCaps, VideoCodecPreference,
    },
    config::{LogLevel, UiLanguage},
    transport::TransportKind,
    viewer::QualityPreset,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Normal,
    Warn,
    Danger,
}

/// Lightweight bilingual UI copy helper (Simplified Chinese default + English).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tr(pub UiLanguage);

macro_rules! tr_strings {
    ($($name:ident => ($zh:literal, $en:literal)),* $(,)?) => {
        impl Tr {
            $(
                #[inline]
                pub const fn $name(self) -> &'static str {
                    self.pick($zh, $en)
                }
            )*
        }
    };
}

impl Tr {
    #[inline]
    pub const fn is_zh(self) -> bool {
        matches!(self.0, UiLanguage::Zh)
    }

    #[inline]
    pub const fn pick(self, zh: &'static str, en: &'static str) -> &'static str {
        if self.is_zh() { zh } else { en }
    }

    pub fn enter_pin_title(self, name: &str) -> String {
        if self.is_zh() {
            format!("输入 {name} 的访问 PIN")
        } else {
            format!("Enter PIN for {name}")
        }
    }

    pub fn active_sessions_count(self, n: usize) -> String {
        if self.is_zh() { format!("当前 {n} 个接入") } else { format!("{n} active") }
    }

    pub fn signed_in_as(self, user: &str, host: &str) -> String {
        if self.is_zh() { format!("已登录：{user}（{host}）") } else { format!("Signed in as {user} ({host})") }
    }

    pub const fn viewer_fullscreen(self, is_full: bool) -> &'static str {
        if is_full { self.pick("退出全屏", "Exit Full") } else { self.pick("全屏", "Full") }
    }

    pub fn resolution_match_local(self, w: u32, h: u32) -> String {
        if self.is_zh() { format!("适配本机屏幕 ({w}×{h})") } else { format!("Match Local ({w}×{h})") }
    }

    pub fn resolution_restore(self, w: u32, h: u32) -> String {
        if self.is_zh() { format!("恢复初始 ({w}×{h})") } else { format!("Restore ({w}×{h})") }
    }

    pub fn monitor_label(self, idx: u32) -> String {
        if self.is_zh() { format!("屏{}", idx + 1) } else { format!("M{}", idx + 1) }
    }

    pub const fn terminal_full(self, full: bool) -> &'static str {
        if full { self.pick("分屏模式", "Split View") } else { self.pick("全屏终端", "Full Term") }
    }

    pub fn reconnecting_banner(self, attempt: u32, delay_secs: u64, reason: &str) -> String {
        if self.is_zh() {
            format!("连接已断开（{reason}）— {delay_secs} 秒后进行第 {attempt} 次自动重连...")
        } else {
            format!("Connection lost ({reason}) — retry #{attempt} in {delay_secs}s...")
        }
    }

    pub fn host_encode_short(self, mode: HostEncodeMode) -> &'static str {
        match mode {
            HostEncodeMode::Auto => self.pick("自动 (含 H.265)", "Auto (H.265)"),
            HostEncodeMode::H264Only => self.pick("仅 H.264", "H.264 Only"),
            HostEncodeMode::SoftwareOnly => self.pick("仅软编", "CPU Only"),
        }
    }

    pub fn host_encode_detail(self, mode: HostEncodeMode) -> &'static str {
        match mode {
            HostEncodeMode::Auto => {
                self.pick("优先 H.265 硬编，异常依次降级", "H.265 HW -> H.264 HW -> CPU")
            }
            HostEncodeMode::H264Only => {
                self.pick("优先 H.264 硬编，异常降级软编", "H.264 HW -> CPU")
            }
            HostEncodeMode::SoftwareOnly => {
                self.pick("强制 CPU 软编 (OpenH264)", "Force OpenH264 CPU")
            }
        }
    }

    pub fn host_encode_status(self, mode: HostEncodeMode, caps: &LocalEncodeCaps) -> (String, StatusTone) {
        let hw = caps.hw_name.unwrap_or("HW");
        let msg = match mode {
            HostEncodeMode::SoftwareOnly => return (
                self.pick(
                    "当前生效：H.264 软编 (SW: OpenH264)",
                    "Active: H.264 software (SW: OpenH264)",
                )
                .to_string(),
                StatusTone::Normal,
            ),
            HostEncodeMode::Auto if caps.hw_h265_degraded => {
                let target = if caps.hw_h264 {
                    format!("H.264 硬编 (HW: {hw})")
                } else {
                    "H.264 软编 (SW: OpenH264)".to_string()
                };
                let target_en = if caps.hw_h264 {
                    format!("H.264 HW (HW: {hw})")
                } else {
                    "H.264 SW (SW: OpenH264)".to_string()
                };
                let text = if self.is_zh() {
                    format!("本机编码：H.265 硬编不可靠，已自动降级至 {target}")
                } else {
                    format!("Host encode: H.265 HW unreliable, degraded to {target_en}")
                };
                return (text, StatusTone::Warn);
            }
            HostEncodeMode::Auto if caps.hw_h265 => {
                let text = if self.is_zh() {
                    format!("本机编码：优先 H.265 硬编，兼容 H.264 硬编 (HW: {hw})")
                } else {
                    format!("Host encode: H.265 HW preferred, H.264 HW ready (HW: {hw})")
                };
                return (text, StatusTone::Normal);
            }
            HostEncodeMode::Auto if caps.hw_h264 => {
                let text = if self.is_zh() {
                    format!("本机编码：无 H.265 硬编，自动降级至 H.264 硬编 (HW: {hw})")
                } else {
                    format!("Host encode: no H.265 HW, falling back to H.264 HW (HW: {hw})")
                };
                return (text, StatusTone::Warn);
            }
            HostEncodeMode::Auto => {
                return (
                    self.pick(
                        "本机编码：无可用硬编，自动降级至 H.264 软编 (SW: OpenH264)",
                        "Host encode: no HW encoder, falling back to H.264 SW (SW: OpenH264)",
                    )
                    .to_string(),
                    StatusTone::Warn,
                );
            }
            HostEncodeMode::H264Only if caps.hw_h264 => {
                let text = if self.is_zh() {
                    format!("本机编码：H.264 硬编 (HW: {hw})，异常降级至 SW: OpenH264")
                } else {
                    format!("Host encode: H.264 HW (HW: {hw}), fallback to SW: OpenH264")
                };
                return (text, StatusTone::Normal);
            }
            HostEncodeMode::H264Only => {
                self.pick(
                    "本机编码：无可用硬编，自动降级至 H.264 软编 (SW: OpenH264)",
                    "Host encode: no HW encoder, falling back to H.264 SW (SW: OpenH264)",
                )
                .to_string()
            }
        };
        (msg, StatusTone::Warn)
    }

    pub fn video_codec_short(self, pref: VideoCodecPreference) -> &'static str {
        match pref {
            VideoCodecPreference::Auto => self.pick("优先 H.265", "Auto (H.265)"),
            VideoCodecPreference::H264Only => self.pick("仅 H.264", "H.264 Only"),
        }
    }

    pub fn viewer_codec_detail(
        self,
        vcodec: VideoCodecPreference,
        dmode: CodecPreference,
        caps: &LocalDecodeCaps,
    ) -> String {
        if vcodec == VideoCodecPreference::H264Only {
            return self
                .pick("强制 H.264 兼容模式", "Force H.264 compatibility")
                .to_string();
        }
        if dmode == CodecPreference::SoftwareOnly
            && caps.sw_h265_backend.is_none()
            && let Some(sw) = caps.sw_h264_backend
        {
            return if self.is_zh() {
                format!("仅软解不支持 H.265，已降级至 H.264 ({})", sw.label())
            } else {
                format!("No H.265 SW decode; degraded to H.264 ({})", sw.label())
            };
        }
        if dmode == CodecPreference::HardwareOnly
            && caps.hw_h265_backend.is_none()
            && let Some(hw) = caps.hw_h264_backend
        {
            return if self.is_zh() {
                format!("无 H.265 硬解，已降级至 H.264 ({})", hw.label())
            } else {
                format!("No H.265 HW decode; degraded to H.264 ({})", hw.label())
            };
        }
        self.pick("两端支持时优先 H.265", "Uses H.265 when supported")
            .to_string()
    }

    pub fn viewer_decode_short(self, mode: CodecPreference) -> &'static str {
        match mode {
            CodecPreference::Auto => self.pick("自动", "Auto"),
            CodecPreference::HardwareOnly => self.pick("仅硬解", "HW Only"),
            CodecPreference::SoftwareOnly => self.pick("仅软解", "SW Only"),
        }
    }

    pub fn viewer_decode_detail(self, mode: CodecPreference) -> &'static str {
        match mode {
            CodecPreference::Auto => self.pick("优先硬解，异常自动降级软解", "HW first, SW fallback"),
            CodecPreference::HardwareOnly => self.pick("强制硬解，不降级软解", "Force HW, no SW fallback"),
            CodecPreference::SoftwareOnly => self.pick("仅使用 CPU 软解", "CPU software decode only"),
        }
    }

    pub fn viewer_decode_status(
        self,
        vcodec: VideoCodecPreference,
        dmode: CodecPreference,
        caps: &LocalDecodeCaps,
    ) -> (String, StatusTone) {
        if caps.missing_dll_error.is_some() {
            return (
                self.pick(
                    "缺少 relaydesk_ffdec.dll，控制端无法解码（无回退方案）",
                    "Missing relaydesk_ffdec.dll; viewer cannot decode (no fallback)",
                )
                .to_string(),
                StatusTone::Danger,
            );
        }
        let sw_h264 = caps
            .sw_h264_backend
            .map(|b| b.label())
            .unwrap_or("SW");
        let sw_h265 = caps.sw_h265_backend.map(|b| b.label());
        let hw_h264 = caps.hw_h264_backend.map(|b| b.label());
        let hw_h265 = caps.hw_h265_backend.map(|b| b.label());

        match (dmode, vcodec) {
            (CodecPreference::Auto, VideoCodecPreference::Auto) => match (hw_h265, hw_h264, sw_h265) {
                (Some(h265), _, Some(sw265)) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：H.265 / H.264 优先 {h265}，异常自动降级至 {sw265}")
                    } else {
                        format!("Decode: H.265 / H.264 prefer {h265}, fallback to {sw265}")
                    };
                    (msg, StatusTone::Normal)
                }
                (Some(h265), _, None) => {
                    let msg = if self.is_zh() {
                        format!(
                            "本机解码：H.265 / H.264 优先 {h265}，异常自动降级至 H.264 / {sw_h264}"
                        )
                    } else {
                        format!(
                            "Decode: H.265 / H.264 prefer {h265}, fallback to H.264 / {sw_h264}"
                        )
                    };
                    (msg, StatusTone::Normal)
                }
                (None, Some(h264), Some(sw265)) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：H.264 用 {h264}；H.265 无硬解，自动降级至 {sw265}")
                    } else {
                        format!("Decode: H.264 via {h264}; no H.265 HW, degraded to {sw265}")
                    };
                    (msg, StatusTone::Warn)
                }
                (None, Some(h264), None) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：无 H.265 硬解，自动降级至 H.264 ({h264})")
                    } else {
                        format!("Decode: no H.265 HW, degraded to H.264 ({h264})")
                    };
                    (msg, StatusTone::Warn)
                }
                (None, None, Some(sw265)) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：无可用硬解，自动降级至 H.265 / H.264 软解 ({sw265})")
                    } else {
                        format!("Decode: no HW decode, degraded to H.265 / H.264 SW ({sw265})")
                    };
                    (msg, StatusTone::Warn)
                }
                (None, None, None) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：无可用硬解，自动降级至 H.264 软解 ({sw_h264})")
                    } else {
                        format!("Decode: no HW decode, degraded to H.264 SW ({sw_h264})")
                    };
                    (msg, StatusTone::Warn)
                }
            },
            (CodecPreference::Auto, VideoCodecPreference::H264Only) => match hw_h264 {
                Some(h264) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：H.264 优先 {h264}，异常自动降级至 {sw_h264}")
                    } else {
                        format!("Decode: H.264 prefer {h264}, fallback to {sw_h264}")
                    };
                    (msg, StatusTone::Normal)
                }
                None => {
                    let msg = if self.is_zh() {
                        format!("本机解码：无 H.264 硬解，自动降级至 H.264 软解 ({sw_h264})")
                    } else {
                        format!("Decode: no H.264 HW, degraded to H.264 SW ({sw_h264})")
                    };
                    (msg, StatusTone::Warn)
                }
            },
            (CodecPreference::SoftwareOnly, VideoCodecPreference::Auto) => match sw_h265 {
                Some(sw265) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：强制使用 H.265 / H.264 软解 ({sw265})")
                    } else {
                        format!("Decode: forcing H.265 / H.264 software ({sw265})")
                    };
                    (msg, StatusTone::Normal)
                }
                None => {
                    let msg = if self.is_zh() {
                        format!("本机解码：仅软解不支持 H.265，已自动降级至 H.264 软解 ({sw_h264})")
                    } else {
                        format!("Decode: no H.265 SW, degraded to H.264 SW ({sw_h264})")
                    };
                    (msg, StatusTone::Warn)
                }
            },
            (CodecPreference::SoftwareOnly, VideoCodecPreference::H264Only) => {
                let msg = if self.is_zh() {
                    format!("本机解码：强制使用 H.264 软解 ({sw_h264})")
                } else {
                    format!("Decode: forcing H.264 software ({sw_h264})")
                };
                (msg, StatusTone::Normal)
            }
            (CodecPreference::HardwareOnly, VideoCodecPreference::Auto) => match (hw_h265, hw_h264) {
                (Some(h265), _) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：强制硬解 H.265 / H.264 ({h265})，不降级软解")
                    } else {
                        format!("Decode: forcing HW H.265 / H.264 ({h265}), no SW fallback")
                    };
                    (msg, StatusTone::Normal)
                }
                (None, Some(h264)) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：无 H.265 硬解，已自动降级至 H.264 硬解 ({h264})")
                    } else {
                        format!("Decode: no H.265 HW, degraded to H.264 HW ({h264})")
                    };
                    (msg, StatusTone::Warn)
                }
                (None, None) => (
                    self.pick(
                        "本机无可用硬件解码，仅硬解模式将无法连接",
                        "No hardware decoder available; HW Only cannot connect",
                    )
                    .to_string(),
                    StatusTone::Danger,
                ),
            },
            (CodecPreference::HardwareOnly, VideoCodecPreference::H264Only) => match hw_h264 {
                Some(h264) => {
                    let msg = if self.is_zh() {
                        format!("本机解码：强制硬解 H.264 ({h264})，不降级软解")
                    } else {
                        format!("Decode: forcing HW H.264 ({h264}), no SW fallback")
                    };
                    (msg, StatusTone::Normal)
                }
                None => (
                    self.pick(
                        "本机无可用 H.264 硬件解码，仅硬解模式将无法连接",
                        "No H.264 hardware decoder available; HW Only cannot connect",
                    )
                    .to_string(),
                    StatusTone::Danger,
                ),
            },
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

    pub fn quality_detail(self, preset: QualityPreset) -> &'static str {
        match preset {
            QualityPreset::AutoAbr => self.pick("动态 1~8 Mbps · 30 fps", "ABR 1–8 Mbps · 30 fps"),
            QualityPreset::Smooth => self.pick("固定 1.5 Mbps · 24 fps", "Fixed 1.5 Mbps · 24 fps"),
            QualityPreset::Balanced => self.pick("固定 4 Mbps · 30 fps", "Fixed 4 Mbps · 30 fps"),
            QualityPreset::High => self.pick("固定 8 Mbps · 60 fps", "Fixed 8 Mbps · 60 fps"),
        }
    }

    pub fn transport_label(self, kind: Option<TransportKind>) -> &'static str {
        match kind {
            Some(TransportKind::LanDirect) => self.pick("局域网直连", "LAN Direct"),
            Some(TransportKind::RelayWss) => self.pick("WSS 中继", "WSS Relay"),
            None => self.connecting(),
        }
    }

    pub fn log_level_short(self, level: LogLevel) -> &'static str {
        match level {
            LogLevel::Off => {
                if self.is_zh() {
                    "关闭"
                } else {
                    "Off"
                }
            }
            LogLevel::Error => "Error",
            LogLevel::Warn => "Warn",
            LogLevel::Info => "Info",
            LogLevel::Debug => "Debug",
            LogLevel::Trace => "Trace",
        }
    }

    pub fn log_level_detail(self, raw: &str) -> String {
        let trimmed = raw.trim();
        let parsed = if trimmed.is_empty() {
            Some(LogLevel::Info)
        } else {
            LogLevel::parse(trimmed)
        };
        match parsed {
            Some(LogLevel::Off) => self.pick("已关闭", "Disabled").to_string(),
            Some(LogLevel::Error) => self.pick("仅错误", "Errors only").to_string(),
            Some(LogLevel::Warn) => self.pick("警告及以上", "Warnings & errors").to_string(),
            Some(LogLevel::Info) => self.pick("常规（默认）", "Standard (default)").to_string(),
            Some(LogLevel::Debug) => self.pick("详细调试", "Verbose debug").to_string(),
            Some(LogLevel::Trace) => self.pick("全量追踪", "Full trace").to_string(),
            None => {
                if self.is_zh() {
                    format!("自定义：{trimmed}")
                } else {
                    format!("Custom: {trimmed}")
                }
            }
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

tr_strings! {
    // Top bar & navigation
    tab_devices => ("设备列表", "Devices"),
    settings => ("设置", "Settings"),
    sign_in => ("登录服务器", "Sign In"),
    switch_server => ("切换服务器 / 代理", "Switch Server / Proxy"),
    sign_out => ("退出登录", "Sign Out"),
    close => ("关闭", "Close"),
    tip_open_settings => ("打开应用设置", "Open Settings"),
    tip_refresh_all => ("刷新在线设备与局域网发现", "Refresh Online & LAN Devices"),
    tip_close_tab => ("关闭并断开此会话", "Close & Disconnect Tab"),
    tip_favorite => ("收藏 / 取消收藏", "Toggle Favorite"),
    tip_remove_history => ("从历史记录移除", "Remove from History"),
    tip_conn_info => ("查看连接通道、解码器与码率详情", "View Transport, Decoder & Bitrate"),
    tip_collapse_bar => ("收起顶部工具栏", "Collapse Toolbar"),
    tip_stop_tunnel => ("停止并删除此转发隧道", "Stop & Remove Tunnel"),

    // Onboarding / Login Card
    welcome_subtitle => ("连接你的中继服务器，跨内网远程控制 Windows 与 Linux 设备", "Connect to your relay server to control Windows & Linux devices anywhere"),
    server_address => ("服务器地址", "Server Address"),
    server_placeholder => ("例如 relay.example.com 或 https://域名:8443", "e.g. relay.example.com or https://host:8443"),
    username => ("用户名", "Username"),
    password => ("密码", "Password"),
    http_proxy => ("HTTP 代理（可选）", "HTTP Proxy (Optional)"),
    http_proxy_placeholder => ("如 http://127.0.0.1:1080", "e.g. http://127.0.0.1:1080"),
    advanced_network => ("高级网络选项（代理 / TLS SNI 伪装）", "Advanced Network (Proxy / TLS SNI)"),
    tls_sni_label => ("TLS SNI 伪装域名（可选）", "TLS SNI Override (Optional)"),
    tls_sni_placeholder => ("如 www.microsoft.com（搭配 IP:443 使用）", "e.g. www.microsoft.com (with IP:443)"),
    tls_sni_warn => ("提示：SNI 伪装未配置证书指纹时将跳过证书校验，存在中间人风险（可在 config.json 中设置 tls_cert_sha256）。", "Note: SNI override skips certificate verification unless tls_cert_sha256 is set in config.json."),
    sign_in_action => ("登录并连接", "Sign In"),
    signing_in => ("正在登录...", "Signing in..."),
    use_lan_only => ("返回设备列表（局域网直连）", "Back to Devices (LAN Direct)"),
    back_to_sign_in => ("登录中继服务器", "Sign In to Relay"),

    // This PC / Host Hero Card (Desktop only)
    allow_remote_control => ("允许远程控制", "Allow Remote Control"),
    service_active_badge => ("系统服务运行中 · 支持锁屏与 UAC", "Windows Service Active · Lock/UAC Ready"),
    host_running_online => ("可被远程控制 · 中继已在线", "Ready · Relay Online"),
    host_running_lan_only => ("可被局域网控制 · 未连中继", "Ready · LAN Only"),
    host_stopped => ("未开启远程控制", "Remote Control Off"),
    lan_address_label => ("局域网地址", "LAN Address"),
    lan_pin_short => ("访问 PIN", "PIN"),
    pin_not_set => ("未设置", "Not set"),
    generate_pin_btn => ("一键生成 PIN", "Generate PIN"),
    regenerate_pin_btn => ("更换", "New"),
    edit_pin_btn => ("修改", "Edit"),
    edit_pin_title => ("设置本机局域网 PIN 码", "Set Local LAN PIN"),
    edit_pin_desc => ("留空保存将清空 PIN（仅允许已登录同一账号的设备连接）。", "Leave blank to clear the PIN (signed-in account access only)."),
    show_pin => ("显示", "Show"),
    hide_pin => ("隐藏", "Hide"),
    copy => ("复制", "Copy"),
    copied => ("已复制", "Copied"),

    // Device Dashboard
    search_placeholder => ("搜索设备名称、系统或局域网 IP...", "Search device name, OS, or LAN IP..."),
    refresh => ("刷新", "Refresh"),
    direct_connect_btn => ("局域网直连", "Direct IP"),
    connect => ("连接", "Connect"),
    switch_to_tab => ("切换窗口", "Switch"),
    menu_connect_desktop => ("连接远程桌面", "Connect Desktop"),
    menu_switch_desktop => ("切换至远程桌面", "Switch to Desktop"),
    menu_open_terminal => ("远程终端", "Terminal"),
    menu_switch_terminal => ("切换至远程终端", "Switch to Terminal"),
    menu_open_files => ("文件传输", "File Transfer"),
    menu_switch_files => ("切换至文件传输", "Switch to File Transfer"),
    tip_device_actions => ("更多连接方式", "More Connection Modes"),
    standalone_mode_terminal => ("独立远程终端 · 无视频流", "Standalone Terminal · No Video"),
    standalone_mode_files => ("独立文件传输 · 无视频流", "Standalone File Transfer · No Video"),
    this_pc_badge => ("本机", "This PC"),
    section_recent_favorites => ("收藏与最近使用", "Favorites & Recent"),
    section_my_devices => ("我的在线设备", "My Online Devices"),
    section_lan_devices => ("局域网发现的设备", "Discovered on Local Network"),
    direct_ip_placeholder => ("输入对方 IP:端口（如 192.168.1.50:21121）", "Target IP:Port (e.g. 192.168.1.50:21121)"),
    direct_pin_placeholder => ("输入对方 PIN 码", "Host PIN"),
    connect_now => ("立即连接", "Connect"),
    badge_online => ("在线", "Online"),
    badge_offline => ("离线", "Offline"),
    badge_lan => ("局域网", "LAN"),
    badge_relay => ("中继", "Relay"),
    badge_pin_unset => ("未设 PIN", "No PIN"),
    badge_pin_needed => ("需 PIN", "PIN Req"),
    badge_pin_saved => ("已保存 PIN", "PIN Saved"),
    empty_devices_title => ("暂无在线设备", "No Online Devices Yet"),
    empty_devices_hint => ("在另一台电脑打开 RelayDesk 并登录同一账号，开启「允许远程控制」后点击刷新即可连接。", "Sign in with the same account on another computer, turn on Allow Remote Control, and tap Refresh."),
    empty_lan_hint => ("局域网模式：点击「刷新」自动发现同网段设备，或点击「局域网直连」输入 IP 连接。", "LAN Mode: Tap Refresh to discover peers on your Wi-Fi, or tap Direct IP to connect manually."),
    no_search_matches => ("没有匹配搜索条件的设备", "No devices match your search"),

    // Settings Drawer
    settings_title => ("应用设置", "Settings"),
    group_device => ("本机与访问安全", "This Device & Access"),
    device_name_label => ("本机显示名称", "Device Name"),
    device_name_placeholder => ("如：办公室 Win10", "e.g. Office Win10"),
    device_name_autosave_hint => ("回车或关闭设置后自动保存", "Auto-saves on Enter or when closing Settings"),
    lan_pin_placeholder => ("留空则仅允许已登录账号访问", "Optional PIN for zero-relay LAN access"),
    save_settings => ("保存设置", "Save Settings"),
    group_server => ("中继服务器与账号", "Relay Server & Account"),
    not_signed_in => ("当前未登录中继服务器", "Not signed in to a relay server"),
    group_video_system => ("远程观看与外观", "Viewing & Appearance"),
    quality_preset_label => ("画质模式", "Video Quality"),
    host_encode_label => ("画面编码（共享本机）", "Screen Encoding (Host)"),
    viewer_codec_label => ("解码格式", "Decode Format"),
    viewer_decode_label => ("解码方式", "Decode Mode"),
    close_to_tray => ("关闭窗口时最小化到系统托盘", "Minimize to tray on close"),
    appearance_dark => ("深色外观", "Dark Appearance"),
    language_label => ("界面语言", "Language"),
    log_level_label => ("日志级别", "Log Level"),
    group_windows_integration => ("Windows 增强功能", "Windows Integration"),
    windows_integration_hint => ("以下操作需要系统管理员（UAC）授权。", "These actions require administrator (UAC) approval."),
    windows_service_title => ("后台服务（锁屏 / UAC）", "Background Service (Lock Screen / UAC)"),
    windows_service_desc => ("开机自启，支持远程锁屏解锁与管理员弹窗操作。", "Auto-starts to unlock the lock screen and control UAC prompts."),
    install_service => ("安装服务（管理员）", "Install Service (Admin)"),
    uninstall_service => ("卸载服务（管理员）", "Uninstall Service (Admin)"),
    privacy_blackout_label => ("被控时黑屏防偷窥（不锁屏）", "Black out screen when controlled"),
    privacy_blackout_desc => ("有远程接入时隐藏本机显示器内容，不影响远程画面，断开自动恢复。", "Hides local monitor output while remotely controlled without locking; restores on disconnect."),
    windows_vdd_title => ("虚拟显示器（无头 / 高分辨率）", "Virtual Display (Headless / HiDPI)"),
    windows_vdd_desc => ("未接物理屏时自动启用 1 块虚拟屏，断开自动移除。", "Automatically adds 1 virtual monitor on headless hosts and removes it on disconnect."),
    install_vdd => ("安装驱动（管理员）", "Install Driver (Admin)"),
    uninstall_vdd => ("卸载驱动（管理员）", "Uninstall Driver (Admin)"),
    group_about => ("关于", "About"),
    about_author_label => ("作者", "by"),
    open_repo_tip => ("在浏览器中打开项目主页", "Open project page in browser"),

    // Remote Viewer Toolbar & Overlays
    connecting => ("正在连接...", "Connecting..."),
    viewer_display => ("显示", "Display"),
    tip_display_menu => ("分辨率与缩放比例", "Resolution & Scale"),
    display_scale_section => ("画面缩放", "Scaling"),
    viewer_fit => ("适应窗口", "Fit Window"),
    viewer_original => ("1:1 原始", "1:1 Original"),
    viewer_keys => ("快捷键", "Keys"),
    viewer_terminal => ("终端", "Term"),
    viewer_tunnels => ("隧道", "Tunnel"),
    viewer_files => ("文件", "Files"),
    viewer_disconnect => ("断开", "Disconnect"),
    viewer_expand_toolbar => ("展开工具栏", "Show Toolbar"),
    resolution_title => ("远端分辨率", "Remote Resolution"),
    resolution_headless_hint => ("远端未连接物理显示器且显卡驱动未暴露更高模式。如需 1080P/2K，请在远端安装虚拟显示器驱动或插入 HDMI 欺骗器。", "Remote host has no physical monitor and exposes no higher GPU mode. Install the Virtual Display Driver on the host to unlock 1080p/2K."),
    conn_info_title => ("连接详情", "Connection Details"),
    conn_device => ("目标设备", "Device"),
    conn_transport => ("传输通道", "Transport"),
    conn_video_codec => ("视频编码", "Video Codec"),
    conn_codec_fallback => ("编码回退", "Codec Fallback"),
    conn_decoder => ("解码后端", "Decoder"),
    conn_quality => ("画质模式", "Quality"),
    conn_resolution => ("画面分辨率", "Resolution"),
    conn_fps_rtt => ("帧率 / 延迟", "FPS / Latency"),
    conn_bitrate => ("实时码率", "Bitrate"),
    conn_copy_details => ("复制连接详情", "Copy Details"),

    // Shortcuts & Mobile Controls (RustDesk Mouse Mode + 2-state Input)
    send_shortcut => ("快捷键：", "Shortcuts:"),
    shortcut_taskmgr => ("任务管理器", "TaskMgr"),
    shortcut_prtsc => ("截屏", "PrtSc"),
    grab_system_keys => ("捕获系统键", "Capture System Keys"),
    tip_grab_system_keys => ("捕获 Win+* / Ctrl+Space / Alt+Tab / Alt+F4 / F10 / 截屏", "Capture Win+* / Ctrl+Space / Alt+Tab / Alt+F4 / F10 / PrintScreen"),
    send_clipboard => ("粘贴剪贴板", "Paste Clip"),
    mobile_mouse_mode => ("鼠标模式", "Mouse Mode"),
    mobile_show_virtual_mouse => ("显示右侧滚轮", "Floating scroll wheel"),
    mobile_show_lr_buttons => ("显示底部左/右键", "Floating L / R buttons"),
    mobile_reset_zoom => ("重置缩放", "Reset Zoom"),
    mobile_input_active_badge => ("输入已激活 · 点此唤起键盘", "Input Active · Tap for Keyboard"),
    mobile_exit_input => ("结束输入", "Done"),
    mobile_gesture_tap_hint => ("单指轻触", "One-finger tap"),
    mobile_gesture_tap_act => ("鼠标左键", "Left click"),
    mobile_gesture_long_hint => ("单指长按", "One-finger long press"),
    mobile_gesture_long_act => ("鼠标右键", "Right click"),
    mobile_gesture_drag_hint => ("双击并移动", "Double-tap & move"),
    mobile_gesture_drag_act => ("鼠标选中拖动", "Left drag select"),
    mobile_gesture_wheel_hint => ("三指垂直滑动", "Three-finger vertical"),
    mobile_gesture_wheel_act => ("鼠标滚轮", "Mouse wheel"),
    mobile_gesture_pan_hint => ("双指移动", "Two-finger move"),
    mobile_gesture_pan_act => ("移动画布", "Move canvas"),
    mobile_gesture_zoom_hint => ("双指缩放", "Two-finger pinch"),
    mobile_gesture_zoom_act => ("缩放画布", "Zoom canvas"),
    mobile_back_devices => ("返回设备列表", "Devices List"),
    mobile_display_settings => ("显示设置", "Display Settings"),
    mobile_dock_activate_input => ("激活输入", "Activate Input"),
    mobile_dock_mouse_mode => ("鼠标模式设置", "Mouse Mode Settings"),
    mobile_dock_terminal => ("远程终端", "Remote Terminal"),
    mobile_dock_files => ("远端文件", "Remote Files"),
    mobile_dock_more => ("更多操作", "More Actions"),
    mobile_dock_collapse => ("收起工具栏", "Collapse Toolbar"),
    mobile_dock_expand => ("展开工具栏", "Expand Toolbar"),

    // Terminal & Tunnels
    terminal_title => ("远程终端 (PTY)", "Remote Terminal (PTY)"),
    terminal_restart => ("重连终端", "Restart"),
    tunnels_title => ("TCP 端口转发隧道", "TCP Port Tunnels"),
    tunnel_add => ("添加隧道", "Add Tunnel"),
    tunnel_empty => ("暂无转发规则。例如将本机 18080 映射到远端 127.0.0.1:8080。", "No active tunnels. Forward e.g. local 18080 -> remote 127.0.0.1:8080."),

    // File Transfer Drawer
    remote_files_title => ("远端文件", "Remote Files"),
    upload_files => ("传文件", "Upload"),
    upload_folder => ("传目录", "Folder"),
    new_folder_placeholder => ("新建文件夹名称...", "New folder name..."),
    create_folder => ("新建", "New"),
    download => ("下载", "Download"),
    rename => ("重命名", "Rename"),
    delete => ("删除", "Delete"),
    file_more_actions => ("更多操作", "More actions"),
    file_parent_dir => ("上级目录", "Parent folder"),
    file_kind_folder => ("文件夹", "Folder"),
    file_kind_drive => ("本地磁盘", "Drive"),
    clear_finished_transfers => ("清除已完成", "Clear done"),
    confirm_delete => ("确认删除", "Confirm"),
    cancel => ("取消", "Cancel"),
    loading => ("正在加载...", "Loading..."),
    empty_folder => ("此文件夹为空", "This folder is empty"),
    transfers_title => ("传输任务", "Transfers"),
    transfer_done => ("已完成", "Done"),
    transfer_failed => ("失败", "Failed"),
    reconnect_now => ("立即重连", "Reconnect Now"),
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

    #[test]
    fn host_and_viewer_status_messages_name_exact_degradation_targets() {
        use relaydesk_core::codec::CodecBackend;

        let zh = Tr(UiLanguage::Zh);
        let en = Tr(UiLanguage::En);

        // 1. Windows host H.265 probe degraded -> explicitly names MediaFoundation H.264
        let degraded_host = LocalEncodeCaps {
            hw_name: Some("MediaFoundation"),
            hw_h264: true,
            hw_h265: false,
            hw_h265_degraded: true,
            hw_h265_degraded_reason: Some("ForceKeyFrame ignored"),
        };
        let (msg, tone) = zh.host_encode_status(HostEncodeMode::Auto, &degraded_host);
        assert_eq!(tone, StatusTone::Warn);
        assert!(msg.contains("H.264 硬编") && msg.contains("MediaFoundation"), "got: {msg}");
        let (msg_en, _) = en.host_encode_status(HostEncodeMode::Auto, &degraded_host);
        assert!(msg_en.contains("H.264 HW") && msg_en.contains("MediaFoundation"), "got: {msg_en}");

        // 2. Windows missing relaydesk_ffdec.dll -> Danger with no fallback
        let missing_dll = LocalDecodeCaps {
            missing_dll_error: Some("missing".into()),
            hw_h265_backend: None,
            hw_h264_backend: None,
            sw_h265_backend: None,
            sw_h264_backend: None,
        };
        let (msg, tone) =
            zh.viewer_decode_status(VideoCodecPreference::Auto, CodecPreference::Auto, &missing_dll);
        assert_eq!(tone, StatusTone::Danger);
        assert!(msg.contains("relaydesk_ffdec.dll"), "got: {msg}");

        // 3. Windows no H.265 HW -> explicitly names SW: FFmpeg target
        let win_h264_hw_only = LocalDecodeCaps {
            missing_dll_error: None,
            hw_h265_backend: None,
            hw_h264_backend: Some(CodecBackend::FfmpegD3d11va),
            sw_h265_backend: Some(CodecBackend::FfmpegSoftware),
            sw_h264_backend: Some(CodecBackend::FfmpegSoftware),
        };
        let (msg, tone) = zh.viewer_decode_status(
            VideoCodecPreference::Auto,
            CodecPreference::Auto,
            &win_h264_hw_only,
        );
        assert_eq!(tone, StatusTone::Warn);
        assert!(
            msg.contains("HW: FFmpeg D3D11VA") && msg.contains("SW: FFmpeg"),
            "got: {msg}"
        );

        // 4. Linux/Android SoftwareOnly + H.265 -> explicitly names SW: OpenH264
        let mobile_caps = LocalDecodeCaps {
            missing_dll_error: None,
            hw_h265_backend: Some(CodecBackend::MediaCodec),
            hw_h264_backend: Some(CodecBackend::MediaCodec),
            sw_h265_backend: None,
            sw_h264_backend: Some(CodecBackend::OpenH264),
        };
        let (msg, tone) = zh.viewer_decode_status(
            VideoCodecPreference::Auto,
            CodecPreference::SoftwareOnly,
            &mobile_caps,
        );
        assert_eq!(tone, StatusTone::Warn);
        assert!(msg.contains("SW: OpenH264"), "got: {msg}");
        let detail = en.viewer_codec_detail(
            VideoCodecPreference::Auto,
            CodecPreference::SoftwareOnly,
            &mobile_caps,
        );
        assert!(detail.contains("SW: OpenH264"), "got: {detail}");
        let (auto_msg, auto_tone) = zh.viewer_decode_status(
            VideoCodecPreference::Auto,
            CodecPreference::Auto,
            &mobile_caps,
        );
        assert_eq!(auto_tone, StatusTone::Normal);
        assert!(
            auto_msg.contains("H.264 / SW: OpenH264"),
            "got: {auto_msg}"
        );
        let (auto_msg_en, _) = en.viewer_decode_status(
            VideoCodecPreference::Auto,
            CodecPreference::Auto,
            &mobile_caps,
        );
        assert!(
            auto_msg_en.contains("H.264 / SW: OpenH264"),
            "got: {auto_msg_en}"
        );
    }
}
