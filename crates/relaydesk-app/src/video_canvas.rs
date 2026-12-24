use crate::i18n::Tr;
use crate::key_grab::{SystemKeyGrabber, send_shortcut, supports_os_key_grab};
use gpui_kit::{
    assets::IconName,
    base::StyledExt,
    component::{
        ActiveTheme, Icon, Sizable, Theme,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        progress::Progress,
        switch::Switch,
    },
    *,
};
use image::{Frame as ImgFrame, RgbaImage};
use relaydesk_core::{
    codec::BgraFrame,
    config::UiLanguage,
    file_transfer::default_downloads_dir,
    transport::TransportKind,
    viewer::{QualityPreset, ViewerEvent, ViewerHandle},
};
use relaydesk_proto::{
    ControlMsg, DisplayInfo, FileEntry, MouseButton as ProtoMouseButton, UnifiedKeyCode,
};
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    Fit,
    Original,
}

impl ScaleMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Fit => Self::Original,
            Self::Original => Self::Fit,
        }
    }
}

#[derive(Clone, Copy)]
struct ViewerPalette {
    bg: Hsla,
    fg: Hsla,
    muted_fg: Hsla,
    secondary: Hsla,
    border: Hsla,
    primary: Hsla,
    success: Hsla,
    warning: Hsla,
    danger: Hsla,
}

impl ViewerPalette {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            bg: theme.background,
            fg: theme.foreground,
            muted_fg: theme.muted_foreground,
            secondary: theme.secondary,
            border: theme.border,
            primary: theme.primary,
            success: theme.success,
            warning: theme.warning,
            danger: theme.danger,
        }
    }
}

fn os_icon(os: &str) -> IconName {
    match os.trim().to_ascii_lowercase().as_str() {
        "linux" => IconName::Terminal,
        "macos" | "darwin" => IconName::Laptop,
        _ => IconName::Monitor,
    }
}

/// Computes 1:1 native-pixel rectangle centered inside `container` (or pinned at origin when larger).
pub fn original_scale_bounds(container: Bounds<Pixels>, src_w: u32, src_h: u32) -> Bounds<Pixels> {
    if src_w == 0 || src_h == 0 {
        return container;
    }
    let cw: f32 = container.size.width.into();
    let ch: f32 = container.size.height.into();
    let w = src_w as f32;
    let h = src_h as f32;
    let ox: f32 = container.origin.x.into();
    let oy: f32 = container.origin.y.into();
    let x = if cw > w { ox + (cw - w) * 0.5 } else { ox };
    let y = if ch > h { oy + (ch - h) * 0.5 } else { oy };
    Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    }
}

/// Computes aspect-ratio-preserving destination rectangle inside `container`.
pub fn fit_aspect_bounds(container: Bounds<Pixels>, src_w: u32, src_h: u32) -> Bounds<Pixels> {
    if src_w == 0 || src_h == 0 {
        return container;
    }
    let cw: f32 = container.size.width.into();
    let ch: f32 = container.size.height.into();
    if cw <= 0.0 || ch <= 0.0 {
        return container;
    }
    let src_ratio = src_w as f32 / src_h as f32;
    let dst_ratio = cw / ch;

    let (w, h) = if dst_ratio > src_ratio {
        (ch * src_ratio, ch)
    } else {
        (cw, cw / src_ratio)
    };
    let ox: f32 = container.origin.x.into();
    let oy: f32 = container.origin.y.into();
    Bounds {
        origin: point(px(ox + (cw - w) * 0.5), px(oy + (ch - h) * 0.5)),
        size: size(px(w), px(h)),
    }
}

/// Maps a window-space pointer position to normalized `[0.0, 1.0]` coordinates inside `fitted`.
pub fn point_to_norm(pos: Point<Pixels>, fitted: Bounds<Pixels>) -> Option<(f32, f32)> {
    let w: f32 = fitted.size.width.into();
    let h: f32 = fitted.size.height.into();
    if w <= 1.0 || h <= 1.0 {
        return None;
    }
    let px_x: f32 = pos.x.into();
    let px_y: f32 = pos.y.into();
    let ox: f32 = fitted.origin.x.into();
    let oy: f32 = fitted.origin.y.into();
    let x = ((px_x - ox) / w).clamp(0.0, 1.0);
    let y = ((px_y - oy) / h).clamp(0.0, 1.0);
    Some((x, y))
}

#[derive(Clone)]
struct CursorOverlay {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    x_norm: f32,
    y_norm: f32,
}

/// Custom GPUI Element painting a decoded BGRA `RenderImage` with aspect-ratio fitting
/// and an optional crisp hardware cursor overlay painted directly at native resolution.
struct VideoSurfaceElement {
    image: Option<Arc<RenderImage>>,
    cursor: Option<CursorOverlay>,
    frame_dims: (u32, u32),
    scale_mode: ScaleMode,
    fitted_bounds_out: Rc<Cell<Bounds<Pixels>>>,
    ime_handler: Option<(FocusHandle, Entity<RemoteViewerView>)>,
}

impl Element for VideoSurfaceElement {
    type RequestLayoutState = ();
    type PrepaintState = Bounds<Pixels>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        match self.scale_mode {
            ScaleMode::Fit => {
                style.size.width = relative(1.0).into();
                style.size.height = relative(1.0).into();
            }
            ScaleMode::Original => {
                style.size.width = px(self.frame_dims.0.max(1) as f32).into();
                style.size.height = px(self.frame_dims.1.max(1) as f32).into();
                style.min_size.width = relative(1.0).into();
                style.min_size.height = relative(1.0).into();
            }
        }
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let fitted = match self.scale_mode {
            ScaleMode::Fit => fit_aspect_bounds(bounds, self.frame_dims.0, self.frame_dims.1),
            ScaleMode::Original => {
                original_scale_bounds(bounds, self.frame_dims.0, self.frame_dims.1)
            }
        };
        self.fitted_bounds_out.set(fitted);
        fitted
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        fitted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some((focus, entity)) = &self.ime_handler {
            window.handle_input(focus, ElementInputHandler::new(bounds, entity.clone()), cx);
        }
        window.paint_quad(fill(bounds, rgb(0x0b0d12)));
        if let Some(img) = &self.image {
            let _ = window.paint_image(
                bounds,
                *fitted,
                Corners::default(),
                Arc::clone(img),
                0,
                false,
            );
        }
        if let Some(cur) = &self.cursor {
            let fw: f32 = fitted.size.width.into();
            let fh: f32 = fitted.size.height.into();
            let ox: f32 = fitted.origin.x.into();
            let oy: f32 = fitted.origin.y.into();
            let src_w = self.frame_dims.0.max(1) as f32;
            let src_h = self.frame_dims.1.max(1) as f32;
            let sx = fw / src_w;
            let sy = fh / src_h;
            let cx_px = ox + cur.x_norm * fw - (cur.hotspot_x as f32) * sx;
            let cy_px = oy + cur.y_norm * fh - (cur.hotspot_y as f32) * sy;
            let cw = ((cur.width as f32) * sx).max(8.0);
            let ch = ((cur.height as f32) * sy).max(8.0);
            let cursor_bounds = Bounds {
                origin: point(px(cx_px), px(cy_px)),
                size: size(px(cw), px(ch)),
            };
            let _ = window.paint_image(
                bounds,
                cursor_bounds,
                Corners::default(),
                Arc::clone(&cur.image),
                0,
                false,
            );
        }
    }
}

fn bgra_to_render_image(frame: BgraFrame) -> Option<Arc<RenderImage>> {
    // GPUI's `RenderImage` natively expects BGRA bytes wrapped inside `image::RgbaImage`.
    let raw = if frame.stride == (frame.width as usize) * 4 {
        frame.data
    } else {
        let row = (frame.width as usize) * 4;
        let mut tight = Vec::with_capacity(row * (frame.height as usize));
        for y in 0..(frame.height as usize) {
            let start = y * frame.stride;
            tight.extend_from_slice(&frame.data[start..start + row]);
        }
        tight
    };
    let img = RgbaImage::from_raw(frame.width, frame.height, raw)?;
    Some(Arc::new(RenderImage::new([ImgFrame::new(img)])))
}

fn cursor_bgra_to_render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let img = RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new([ImgFrame::new(img)])))
}

fn map_mouse_button(btn: MouseButton) -> Option<ProtoMouseButton> {
    match btn {
        MouseButton::Left => Some(ProtoMouseButton::Left),
        MouseButton::Right => Some(ProtoMouseButton::Right),
        MouseButton::Middle => Some(ProtoMouseButton::Middle),
        MouseButton::Navigate(NavigationDirection::Back) => Some(ProtoMouseButton::Back),
        MouseButton::Navigate(NavigationDirection::Forward) => Some(ProtoMouseButton::Forward),
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn join_remote_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        return format!("/{name}");
    }
    let sep = if dir.contains('\\') { '\\' } else { '/' };
    let trimmed = dir.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        name.to_string()
    } else {
        format!("{trimmed}{sep}{name}")
    }
}

#[derive(Clone)]
struct TransferRow {
    id: u64,
    name: String,
    done_bytes: u64,
    total_bytes: u64,
    is_upload: bool,
    finished: bool,
    ok: bool,
    detail: String,
}

/// Isolated GPUI view for an active remote desktop session.
/// Explicitly evicts every replaced `RenderImage` via `cx.drop_image` to keep VRAM bounded.
pub struct RemoteViewerView {
    language: UiLanguage,
    handle: ViewerHandle,
    focus_handle: FocusHandle,
    current_frame: Option<Arc<RenderImage>>,
    stale_frame: Option<Arc<RenderImage>>,
    frame_dims: (u32, u32),
    fitted_bounds: Rc<Cell<Bounds<Pixels>>>,
    last_modifiers: Modifiers,

    // Remote hardware cursor state
    cursor_image: Option<Arc<RenderImage>>,
    cursor_size: (u32, u32),
    cursor_hotspot: (i32, i32),
    cursor_pos: (f32, f32),
    cursor_visible: bool,

    // Multi-monitor state
    displays: Vec<DisplayInfo>,
    active_display: u32,

    // Native Chinese/CJK IME & system shortcut passthrough state
    ime_preedit: String,
    last_mouse_window_pos: Rc<Cell<Point<Pixels>>>,
    show_shortcuts_bar: bool,
    show_conn_info: bool,
    toolbar_collapsed: bool,
    last_fullscreen: bool,
    grab_system_keys: bool,
    canvas_focused: bool,
    key_grabber: SystemKeyGrabber,
    _focus_sub: Subscription,
    _blur_sub: Subscription,

    // File transfer drawer state
    show_files_panel: bool,
    remote_dir: String,
    remote_parent: Option<String>,
    remote_entries: Vec<FileEntry>,
    files_error: Option<String>,
    pending_delete_path: Option<String>,
    new_folder_input: Entity<InputState>,
    _mkdir_enter_sub: Subscription,
    transfers: Vec<TransferRow>,

    // View & quality state
    scale_mode: ScaleMode,
    quality_preset: QualityPreset,
    reconnecting: Option<(u32, u64, String)>,
    disconnected_reason: Option<String>,

    // Session info
    hostname: String,
    os: String,
    decoder_backend: &'static str,
    transport: Option<TransportKind>,
    fps: f32,
    rtt_ms: u64,
    kbps: u32,
    notice_banner: Option<String>,
    on_title_changed: Rc<dyn Fn(String, &mut App)>,
    on_close: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    _pump_task: Task<()>,
}

impl RemoteViewerView {
    pub fn new(
        handle: ViewerHandle,
        mut event_rx: mpsc::Receiver<ViewerEvent>,
        language: UiLanguage,
        on_title_changed: impl Fn(String, &mut App) + 'static,
        on_close: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tr = Tr(language);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let key_grabber = SystemKeyGrabber::new(handle.clone());
        let focus_sub = cx.on_focus(&focus_handle, window, |this, _window, cx| {
            this.canvas_focused = true;
            this.sync_key_grab();
            cx.notify();
        });
        let blur_sub = cx.on_blur(&focus_handle, window, |this, _window, cx| {
            this.canvas_focused = false;
            this.ime_preedit.clear();
            this.release_modifiers();
            this.sync_key_grab();
            cx.notify();
        });

        let new_folder_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr.new_folder_placeholder())
        });
        let mkdir_enter_sub =
            cx.subscribe_in(&new_folder_input, window, |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.create_remote_folder(window, cx);
                }
            });

        let pump_task = cx.spawn_in(window, async move |weak, cx| {
            while let Some(first) = event_rx.recv().await {
                // Coalesce bursty frames so the UI always renders the newest decoded frame.
                let mut batch = vec![first];
                while let Ok(more) = event_rx.try_recv() {
                    batch.push(more);
                }

                let ok = weak.update_in(cx, |view, window, cx| {
                    let mut latest_bgra: Option<BgraFrame> = None;
                    let tr = Tr(view.language);
                    for ev in batch {
                        match ev {
                            ViewerEvent::Connected {
                                transport,
                                hostname,
                                os,
                                width,
                                height,
                                decoder_backend,
                            } => {
                                view.transport = Some(transport);
                                view.hostname = hostname;
                                view.os = os;
                                view.decoder_backend = decoder_backend;
                                view.frame_dims = (width, height);
                                view.reconnecting = None;
                                view.disconnected_reason = None;
                                view.notice_banner = None;
                                let title = format!(
                                    "{} · {}",
                                    view.hostname,
                                    tr.transport_label(Some(transport))
                                );
                                let cb = Rc::clone(&view.on_title_changed);
                                cb(title, cx);
                                tracing::info!(
                                    transport = transport.label(),
                                    hostname = %view.hostname,
                                    os = %view.os,
                                    width,
                                    height,
                                    decoder = decoder_backend,
                                    "RemoteViewerView connected"
                                );
                            }
                            ViewerEvent::Frame(bgra) => {
                                latest_bgra = Some(bgra);
                            }
                            ViewerEvent::Displays {
                                displays,
                                active_index,
                            } => {
                                view.displays = displays;
                                view.active_display = active_index;
                            }
                            ViewerEvent::CursorShape {
                                width,
                                height,
                                hotspot_x,
                                hotspot_y,
                                bgra,
                            } => {
                                if let Some(img) = cursor_bgra_to_render_image(width, height, bgra)
                                {
                                    if let Some(old) = view.cursor_image.replace(img) {
                                        cx.drop_image(old, Some(window));
                                    }
                                    view.cursor_size = (width, height);
                                    view.cursor_hotspot = (hotspot_x, hotspot_y);
                                }
                            }
                            ViewerEvent::CursorPos {
                                x_norm,
                                y_norm,
                                visible,
                            } => {
                                view.cursor_pos = (x_norm, y_norm);
                                view.cursor_visible = visible;
                            }
                            ViewerEvent::FileList {
                                path,
                                parent,
                                entries,
                                error,
                            } => {
                                view.remote_dir = path;
                                view.remote_parent = parent;
                                view.remote_entries = entries;
                                view.files_error = error;
                                view.pending_delete_path = None;
                            }
                            ViewerEvent::TransferProgress {
                                id,
                                name,
                                done_bytes,
                                total_bytes,
                                is_upload,
                            } => {
                                if let Some(row) = view.transfers.iter_mut().find(|r| r.id == id) {
                                    row.done_bytes = done_bytes;
                                    row.total_bytes = total_bytes;
                                } else {
                                    view.transfers.insert(
                                        0,
                                        TransferRow {
                                            id,
                                            name,
                                            done_bytes,
                                            total_bytes,
                                            is_upload,
                                            finished: false,
                                            ok: true,
                                            detail: String::new(),
                                        },
                                    );
                                    view.transfers.truncate(8);
                                }
                            }
                            ViewerEvent::TransferFinished {
                                id,
                                name,
                                ok,
                                detail,
                                is_upload,
                            } => {
                                if let Some(row) = view.transfers.iter_mut().find(|r| r.id == id) {
                                    row.finished = true;
                                    row.ok = ok;
                                    if ok {
                                        row.done_bytes = row.total_bytes;
                                    }
                                    row.detail = detail.clone();
                                } else {
                                    view.transfers.insert(
                                        0,
                                        TransferRow {
                                            id,
                                            name: name.clone(),
                                            done_bytes: 0,
                                            total_bytes: 0,
                                            is_upload,
                                            finished: true,
                                            ok,
                                            detail: detail.clone(),
                                        },
                                    );
                                    view.transfers.truncate(8);
                                }
                                if !ok {
                                    view.notice_banner = Some(if tr.is_zh() {
                                        format!("传输失败（{name}）：{detail}")
                                    } else {
                                        format!("Transfer failed ({name}): {detail}")
                                    });
                                }
                                if ok && is_upload && view.show_files_panel {
                                    view.handle.list_files(view.remote_dir.clone());
                                }
                            }
                            ViewerEvent::Notice(msg) => {
                                view.notice_banner = Some(msg);
                            }
                            ViewerEvent::DecoderChanged(label) => {
                                view.decoder_backend = label;
                            }
                            ViewerEvent::Stats { fps, rtt_ms, kbps } => {
                                view.fps = fps;
                                view.rtt_ms = rtt_ms;
                                view.kbps = kbps;
                                tracing::debug!(fps, rtt_ms, kbps, "RemoteViewerView stats");
                            }
                            ViewerEvent::Clipboard(_) => {}
                            ViewerEvent::Reconnecting {
                                attempt,
                                delay_secs,
                                reason,
                            } => {
                                view.disconnected_reason = None;
                                view.reconnecting = Some((attempt, delay_secs, reason));
                                let title = if tr.is_zh() {
                                    format!("{} · 重连中", view.hostname)
                                } else {
                                    format!("{} · Reconnecting", view.hostname)
                                };
                                let cb = Rc::clone(&view.on_title_changed);
                                cb(title, cx);
                            }
                            ViewerEvent::Disconnected(reason) => {
                                view.reconnecting = None;
                                view.disconnected_reason = Some(reason.clone());
                                view.notice_banner = None;
                                let title = if tr.is_zh() {
                                    format!("{} · 已断开", view.hostname)
                                } else {
                                    format!("{} · Offline", view.hostname)
                                };
                                let cb = Rc::clone(&view.on_title_changed);
                                cb(title, cx);
                            }
                        }
                    }

                    if let Some(bgra) = latest_bgra {
                        let dims = (bgra.width, bgra.height);
                        if let Some(img) = bgra_to_render_image(bgra) {
                            view.frame_dims = dims;
                            // Drop the previous frame from GPUI's GPU sprite atlas to prevent VRAM growth.
                            if let Some(old) = view.stale_frame.take() {
                                cx.drop_image(old, Some(window));
                            }
                            view.stale_frame = view.current_frame.replace(img);
                        }
                    }
                    cx.notify();
                });

                if ok.is_err() {
                    break;
                }
            }
        });

        Self {
            language,
            handle,
            focus_handle,
            current_frame: None,
            stale_frame: None,
            frame_dims: (1920, 1080),
            fitted_bounds: Rc::new(Cell::new(Bounds::default())),
            last_modifiers: Modifiers::default(),
            cursor_image: None,
            cursor_size: (0, 0),
            cursor_hotspot: (0, 0),
            cursor_pos: (0.0, 0.0),
            cursor_visible: false,
            displays: Vec::new(),
            active_display: 0,
            ime_preedit: String::new(),
            last_mouse_window_pos: Rc::new(Cell::new(point(px(200.0), px(200.0)))),
            show_shortcuts_bar: false,
            show_conn_info: false,
            toolbar_collapsed: false,
            last_fullscreen: false,
            grab_system_keys: false,
            canvas_focused: true,
            key_grabber,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
            show_files_panel: false,
            remote_dir: String::new(),
            remote_parent: None,
            remote_entries: Vec::new(),
            files_error: None,
            pending_delete_path: None,
            new_folder_input,
            _mkdir_enter_sub: mkdir_enter_sub,
            transfers: Vec::new(),
            scale_mode: ScaleMode::Fit,
            quality_preset: QualityPreset::AutoAbr,
            reconnecting: None,
            disconnected_reason: None,
            hostname: tr.connecting().to_string(),
            os: String::new(),
            decoder_backend: "H.264",
            transport: None,
            fps: 0.0,
            rtt_ms: 0,
            kbps: 0,
            notice_banner: None,
            on_title_changed: Rc::new(on_title_changed),
            on_close: Rc::new(on_close),
            _pump_task: pump_task,
        }
    }

    pub fn set_language(
        &mut self,
        language: UiLanguage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.language = language;
        let tr = Tr(language);
        self.new_folder_input.update(cx, |s, cx| {
            s.set_placeholder(tr.new_folder_placeholder(), window, cx);
        });
        cx.notify();
    }

    pub fn on_tab_activated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.canvas_focused = true;
        self.focus_handle.focus(window, cx);
        self.handle.set_stream_paused(false);
        self.sync_key_grab();
        cx.notify();
    }

    pub fn on_tab_deactivated(&mut self) {
        self.canvas_focused = false;
        self.ime_preedit.clear();
        self.release_modifiers();
        self.handle.set_stream_paused(true);
        self.sync_key_grab();
    }

    pub fn release_modifiers(&mut self) {
        self.sync_modifiers(Modifiers::default());
    }

    fn sync_key_grab(&mut self) {
        self.key_grabber
            .set_active(self.grab_system_keys && self.canvas_focused);
    }

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality_preset = self.quality_preset.next();
        self.handle.set_quality_preset(self.quality_preset);
        cx.notify();
    }

    fn toggle_scale_mode(&mut self, cx: &mut Context<Self>) {
        self.scale_mode = self.scale_mode.toggle();
        cx.notify();
    }

    fn set_key_grab(&mut self, active: bool, cx: &mut Context<Self>) {
        self.grab_system_keys = active;
        self.sync_key_grab();
        cx.notify();
    }

    fn latency_dot_color(&self, p: ViewerPalette) -> Hsla {
        if self.transport.is_none() || self.reconnecting.is_some() {
            p.muted_fg
        } else if self.rtt_ms < 60 {
            p.success
        } else if self.rtt_ms < 150 {
            p.warning
        } else {
            p.danger
        }
    }

    fn render_shortcuts_bar(&self, p: ViewerPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = Tr(self.language);
        let shortcuts: &[(&str, &[UnifiedKeyCode])] = &[
            ("Win", &[UnifiedKeyCode::MetaLeft]),
            ("Alt+Tab", &[UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]),
            ("Win+D", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD]),
            ("Win+E", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyE]),
            ("Win+R", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyR]),
            ("Win+L", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyL]),
            (
                tr.shortcut_taskmgr(),
                &[
                    UnifiedKeyCode::ControlLeft,
                    UnifiedKeyCode::ShiftLeft,
                    UnifiedKeyCode::Escape,
                ],
            ),
            (tr.shortcut_prtsc(), &[UnifiedKeyCode::PrintScreen]),
        ];

        let handle_cad = self.handle.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_3()
            .py_1p5()
            .gap_2()
            .bg(p.bg)
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::Keyboard).xsmall().text_color(p.muted_fg))
                    .child(
                        Label::new(tr.send_shortcut())
                            .text_xs()
                            .text_color(p.muted_fg),
                    )
                    .children(shortcuts.iter().enumerate().map(|(idx, (label, keys))| {
                        let h = self.handle.clone();
                        let seq: Vec<UnifiedKeyCode> = keys.to_vec();
                        Button::new(("sc-btn", idx))
                            .outline()
                            .xsmall()
                            .label(*label)
                            .on_click(move |_, _, _| {
                                send_shortcut(&h, &seq);
                            })
                    }))
                    .child(
                        Button::new("sc-cad")
                            .outline()
                            .xsmall()
                            .icon(IconName::Shield)
                            .label("Ctrl+Alt+Del")
                            .on_click(move |_, _, _| {
                                handle_cad.send_control(ControlMsg::SendCtrlAltDel);
                            }),
                    ),
            )
            .children(supports_os_key_grab().then(|| {
                Switch::new("sw-grab-keys")
                    .checked(self.grab_system_keys)
                    .label(tr.grab_system_keys())
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_key_grab(*checked, cx);
                    }))
            }))
    }

    fn render_conn_info_popover(
        &self,
        p: ViewerPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tr = Tr(self.language);
        let rows = [
            (
                tr.conn_transport(),
                tr.transport_label(self.transport).to_string(),
            ),
            (tr.conn_decoder(), self.decoder_backend.to_string()),
            (
                tr.conn_resolution(),
                format!("{} × {}", self.frame_dims.0, self.frame_dims.1),
            ),
            (
                tr.conn_fps_rtt(),
                format!("{:.0} fps · {} ms", self.fps, self.rtt_ms),
            ),
            (tr.conn_bitrate(), format!("{} kbps", self.kbps)),
        ];

        div()
            .absolute()
            .top_2()
            .left_3()
            .w(px(260.0))
            .p_3()
            .gap_2()
            .rounded_lg()
            .bg(p.bg)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb_1p5()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(IconName::Activity).xsmall().text_color(p.primary))
                            .child(Label::new(tr.conn_info_title()).text_xs().font_semibold()),
                    )
                    .child(
                        Button::new("btn-close-conn-info")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_conn_info = false;
                                cx.notify();
                            })),
                    ),
            )
            .children(rows.into_iter().map(|(k, v)| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(Label::new(k).text_xs().text_color(p.muted_fg))
                    .child(Label::new(v).text_xs().font_medium())
            }))
    }

    fn sync_modifiers(&mut self, next: Modifiers) {
        let pairs = [
            (
                self.last_modifiers.control,
                next.control,
                UnifiedKeyCode::ControlLeft,
            ),
            (
                self.last_modifiers.shift,
                next.shift,
                UnifiedKeyCode::ShiftLeft,
            ),
            (self.last_modifiers.alt, next.alt, UnifiedKeyCode::AltLeft),
            (
                self.last_modifiers.platform,
                next.platform,
                UnifiedKeyCode::MetaLeft,
            ),
        ];
        for (prev, curr, code) in pairs {
            if prev != curr {
                self.handle
                    .send_control(ControlMsg::KeyEvent { code, down: curr });
            }
        }
        self.last_modifiers = next;
    }

    fn toggle_files_panel(&mut self, cx: &mut Context<Self>) {
        self.show_files_panel = !self.show_files_panel;
        self.pending_delete_path = None;
        if self.show_files_panel {
            self.handle.list_files(self.remote_dir.clone());
        }
        cx.notify();
    }

    fn pick_and_upload_files(&mut self, cx: &mut Context<Self>) {
        let tr = Tr(self.language);
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr.pick("选择要上传到远端的文件", "Upload files to remote machine").into()),
        });
        let handle = self.handle.clone();
        let dest_dir = self.remote_dir.clone();
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let count = paths.len();
                for path in paths {
                    handle.upload_file(path, dest_dir.clone());
                }
                if count > 0 {
                    let _ = weak.update(cx, |this, cx| {
                        let tr = Tr(this.language);
                        this.notice_banner = Some(if tr.is_zh() {
                            format!("正在上传 {count} 个文件...")
                        } else {
                            format!("Uploading {count} file(s)...")
                        });
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn create_remote_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_folder_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let target = join_remote_path(&self.remote_dir, &name);
        self.handle.mkdir(target);
        self.new_folder_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        cx.notify();
    }

    pub fn cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.grab_system_keys = false;
        self.sync_key_grab();
        self.ime_preedit.clear();
        self.release_modifiers();
        self.handle.disconnect();
        if let Some(old) = self.current_frame.take() {
            cx.drop_image(old, Some(window));
        }
        if let Some(old) = self.stale_frame.take() {
            cx.drop_image(old, Some(window));
        }
        if let Some(old) = self.cursor_image.take() {
            cx.drop_image(old, Some(window));
        }
    }

    fn render_files_drawer(&self, p: ViewerPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = Tr(self.language);
        let handle_up = self.handle.clone();
        let handle_ref = self.handle.clone();
        let parent_opt = self.remote_parent.clone();
        let cur_dir = self.remote_dir.clone();
        let cur_dir_label = if self.remote_dir.is_empty() {
            tr.loading().to_string()
        } else {
            self.remote_dir.clone()
        };

        div()
            .flex()
            .flex_col()
            .w(px(360.0))
            .h_full()
            .bg(p.bg)
            .border_l_1()
            .border_color(p.border)
            .p_3()
            .gap_2p5()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(IconName::Folder).small().text_color(p.primary))
                            .child(Label::new(tr.remote_files_title()).text_sm().font_semibold()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("btn-files-up")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::ArrowUp)
                                    .tooltip(tr.parent_dir_tip())
                                    .on_click(move |_, _, _| {
                                        if let Some(parent) = &parent_opt {
                                            handle_up.list_files(parent.clone());
                                        }
                                    }),
                            )
                            .child(
                                Button::new("btn-files-refresh")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(tr.refresh())
                                    .on_click(move |_, _, _| {
                                        handle_ref.list_files(cur_dir.clone());
                                    }),
                            )
                            .child(
                                Button::new("btn-files-upload")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Upload)
                                    .label(tr.upload_files())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_and_upload_files(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-files-close")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_files_panel = false;
                                        this.pending_delete_path = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(p.secondary)
                    .border_1()
                    .border_color(p.border)
                    .overflow_hidden()
                    .child(
                        Label::new(cur_dir_label)
                            .text_xs()
                            .text_color(p.muted_fg),
                    ),
            )
            .children(self.files_error.clone().map(|err| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(p.danger)
                    .child(Icon::new(IconName::CircleAlert).xsmall().text_color(p.danger))
                    .child(Label::new(err).text_xs().text_color(p.danger))
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().child(Input::new(&self.new_folder_input)))
                    .child(
                        Button::new("btn-mkdir")
                            .outline()
                            .small()
                            .icon(IconName::FolderPlus)
                            .tooltip(tr.new_folder_tip())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_remote_folder(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("remote-files-scroll")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .overflow_y_scroll()
                    .children(if self.remote_entries.is_empty() && !self.remote_dir.is_empty() {
                        vec![
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .py_8()
                                .gap_1p5()
                                .child(Icon::new(IconName::Folder).text_color(p.muted_fg))
                                .child(
                                    Label::new(tr.empty_folder())
                                        .text_xs()
                                        .text_color(p.muted_fg),
                                )
                                .into_any_element(),
                        ]
                    } else {
                        self.remote_entries
                            .iter()
                            .enumerate()
                            .map(|(idx, entry)| {
                                let path_open = entry.path.clone();
                                let path_dl = entry.path.clone();
                                let path_del = entry.path.clone();
                                let path_confirm = entry.path.clone();
                                let is_confirming = self
                                    .pending_delete_path
                                    .as_deref()
                                    .is_some_and(|pending| pending == entry.path);
                                let h_open = self.handle.clone();
                                let h_dl = self.handle.clone();
                                let h_del = self.handle.clone();
                                let is_dir = entry.is_dir;
                                let name = entry.name.clone();
                                let size_str = (!is_dir).then(|| format_bytes(entry.size));

                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .px_2()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(if is_confirming { p.secondary } else { p.bg })
                                    .border_1()
                                    .border_color(if is_confirming { p.danger } else { p.border })
                                    .gap_1p5()
                                    .child(if is_dir {
                                        div()
                                            .id(("dir-row-hit", idx))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .flex_1()
                                            .gap_2()
                                            .overflow_hidden()
                                            .cursor_pointer()
                                            .on_click(move |_, _, _| {
                                                h_open.list_files(path_open.clone());
                                            })
                                            .child(
                                                Icon::new(IconName::Folder)
                                                    .xsmall()
                                                    .text_color(p.warning),
                                            )
                                            .child(
                                                Label::new(name)
                                                    .text_xs()
                                                    .font_medium(),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .flex_1()
                                            .gap_2()
                                            .overflow_hidden()
                                            .child(
                                                Icon::new(IconName::File)
                                                    .xsmall()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .overflow_hidden()
                                                    .child(Label::new(name).text_xs())
                                                    .children(size_str.map(|sz| {
                                                        Label::new(sz)
                                                            .text_xs()
                                                            .text_color(p.muted_fg)
                                                    })),
                                            )
                                            .into_any_element()
                                    })
                                    .child(if is_confirming {
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new(("file-del-confirm", idx))
                                                    .danger()
                                                    .xsmall()
                                                    .label(tr.confirm_delete())
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.pending_delete_path = None;
                                                            h_del.delete_remote(path_del.clone());
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("file-del-cancel", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .label(tr.cancel())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pending_delete_path = None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .children(if is_dir {
                                                vec![
                                                    Icon::new(IconName::ChevronRight)
                                                        .xsmall()
                                                        .text_color(p.muted_fg)
                                                        .into_any_element(),
                                                ]
                                            } else {
                                                vec![
                                                    Button::new(("file-dl", idx))
                                                        .ghost()
                                                        .xsmall()
                                                        .compact()
                                                        .icon(IconName::Download)
                                                        .tooltip(tr.download_tip())
                                                        .on_click(move |_, _, _| {
                                                            h_dl.download_file(
                                                                path_dl.clone(),
                                                                default_downloads_dir(),
                                                            );
                                                        })
                                                        .into_any_element(),
                                                ]
                                            })
                                            .child(
                                                Button::new(("file-del", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(IconName::Trash)
                                                    .tooltip(tr.delete_tip())
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.pending_delete_path =
                                                                Some(path_confirm.clone());
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                            .into_any_element()
                                    })
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
            .children((!self.transfers.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        Label::new(tr.transfers_title())
                            .text_xs()
                            .font_semibold()
                            .text_color(p.muted_fg),
                    )
                    .children(self.transfers.iter().enumerate().map(|(idx, tr_row)| {
                        let pct = if tr_row.total_bytes > 0 {
                            ((tr_row.done_bytes as f64 / tr_row.total_bytes as f64) * 100.0)
                                .clamp(0.0, 100.0) as f32
                        } else if tr_row.finished && tr_row.ok {
                            100.0
                        } else {
                            0.0
                        };
                        let dir_icon = if tr_row.is_upload {
                            IconName::Upload
                        } else {
                            IconName::Download
                        };
                        let right_text = if tr_row.finished {
                            if tr_row.ok {
                                tr.transfer_done().to_string()
                            } else {
                                format!("{}: {}", tr.transfer_failed(), tr_row.detail)
                            }
                        } else {
                            format!(
                                "{:.0}% · {}/{}",
                                pct,
                                format_bytes(tr_row.done_bytes),
                                format_bytes(tr_row.total_bytes)
                            )
                        };
                        let cancel_id = tr_row.id;
                        let h_cancel = self.handle.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_2()
                            .rounded_md()
                            .bg(p.secondary)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .flex_1()
                                            .overflow_hidden()
                                            .child(
                                                Icon::new(dir_icon)
                                                    .xsmall()
                                                    .text_color(p.primary),
                                            )
                                            .child(Label::new(tr_row.name.clone()).text_xs()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Label::new(right_text)
                                                    .text_xs()
                                                    .text_color(if tr_row.finished && !tr_row.ok {
                                                        p.danger
                                                    } else if tr_row.finished {
                                                        p.success
                                                    } else {
                                                        p.muted_fg
                                                    }),
                                            )
                                            .children((!tr_row.finished).then(|| {
                                                Button::new(("tr-cancel", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(IconName::X)
                                                    .on_click(move |_, _, _| {
                                                        h_cancel.cancel_transfer(cancel_id);
                                                    })
                                            })),
                                    ),
                            )
                            .children((!tr_row.finished).then(|| {
                                Progress::new(("tr-progress", idx))
                                    .xsmall()
                                    .value(pct)
                            }))
                    }))
            }))
    }
}

impl EntityInputHandler for RemoteViewerView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.ime_preedit.encode_utf16().collect();
        let start = range.start.min(utf16.len());
        let end = range.end.min(utf16.len()).max(start);
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&utf16[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.ime_preedit.encode_utf16().count();
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let len = self.ime_preedit.encode_utf16().count();
        (len > 0).then_some(0..len)
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.ime_preedit.is_empty() {
            self.ime_preedit.clear();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_composing = !self.ime_preedit.is_empty();
        self.ime_preedit.clear();
        if !text.is_empty() && (was_composing || !text.is_ascii() || text.chars().count() > 1) {
            self.handle.send_control(ControlMsg::TextInput {
                text: text.to_string(),
            });
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_preedit = new_text.to_string();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let pos = self.last_mouse_window_pos.get();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();
        let ox: f32 = element_bounds.origin.x.into();
        let oy: f32 = element_bounds.origin.y.into();
        let w: f32 = element_bounds.size.width.into();
        let h: f32 = element_bounds.size.height.into();
        let x = px_x.clamp(ox + 12.0, (ox + w - 24.0).max(ox + 12.0));
        let y = px_y.clamp(oy + 12.0, (oy + h - 32.0).max(oy + 12.0));
        Some(Bounds {
            origin: point(px(x), px(y)),
            size: size(px(2.0), px(22.0)),
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.ime_preedit.encode_utf16().count())
    }
}

impl Render for RemoteViewerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_fullscreen = window.is_fullscreen();
        if is_fullscreen != self.last_fullscreen {
            self.last_fullscreen = is_fullscreen;
            self.toolbar_collapsed = is_fullscreen;
        }

        let p = ViewerPalette::from_theme(cx.theme());
        let tr = Tr(self.language);
        let dot_color = self.latency_dot_color(p);
        let active_transfers = self.transfers.iter().filter(|t| !t.finished).count();

        let handle_move = self.handle.clone();
        let handle_down = self.handle.clone();
        let handle_up = self.handle.clone();
        let handle_wheel = self.handle.clone();
        let handle_idr = self.handle.clone();
        let handle_reconn = self.handle.clone();
        let on_close_banner = Rc::clone(&self.on_close);
        let on_close_disconn = Rc::clone(&self.on_close);
        let on_close_toolbar = Rc::clone(&self.on_close);
        let on_close_pill = Rc::clone(&self.on_close);
        let fitted_move = Rc::clone(&self.fitted_bounds);
        let fitted_down = Rc::clone(&self.fitted_bounds);
        let mouse_pos_move = Rc::clone(&self.last_mouse_window_pos);
        let mouse_pos_down = Rc::clone(&self.last_mouse_window_pos);
        let focus_click = self.focus_handle.clone();
        let self_entity = cx.entity();

        let cursor_overlay = self
            .cursor_visible
            .then(|| {
                self.cursor_image.as_ref().map(|img| CursorOverlay {
                    image: Arc::clone(img),
                    width: self.cursor_size.0,
                    height: self.cursor_size.1,
                    hotspot_x: self.cursor_hotspot.0,
                    hotspot_y: self.cursor_hotspot.1,
                    x_norm: self.cursor_pos.0,
                    y_norm: self.cursor_pos.1,
                })
            })
            .flatten();

        let display_buttons: Vec<AnyElement> = if self.displays.len() > 1 {
            self.displays
                .iter()
                .map(|d| {
                    let idx = d.index;
                    let is_active = idx == self.active_display;
                    let h = self.handle.clone();
                    let label = tr.monitor_label(idx);
                    let btn = Button::new(("disp-btn", idx as usize))
                        .xsmall()
                        .label(label);
                    let btn = if is_active { btn.primary() } else { btn.ghost() };
                    btn.on_click(move |_, _, _| {
                        h.select_display(idx);
                    })
                    .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };

        let compact_health = if self.transport.is_some() {
            format!("{}ms · {:.0}fps", self.rtt_ms, self.fps)
        } else {
            tr.connecting().to_string()
        };
        let scale_label = match self.scale_mode {
            ScaleMode::Fit => tr.viewer_fit(),
            ScaleMode::Original => tr.viewer_original(),
        };
        let files_label = if active_transfers > 0 {
            format!("{} ({active_transfers})", tr.viewer_files())
        } else {
            tr.viewer_files().to_string()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .children((!self.toolbar_collapsed).then(|| {
                // Slim, icon-led viewer toolbar (never overflows on 1080p or 960px windows)
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .bg(p.secondary)
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        // Left: host identity, clickable health pill, multi-monitor selector
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(os_icon(&self.os)).small().text_color(p.muted_fg))
                            .child(Label::new(self.hostname.clone()).text_sm().font_semibold())
                            .child(
                                div()
                                    .id("btn-conn-health")
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(if self.show_conn_info {
                                        p.primary
                                    } else {
                                        p.border
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_conn_info = !this.show_conn_info;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded_full()
                                            .bg(dot_color),
                                    )
                                    .child(
                                        Label::new(compact_health.clone())
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    )
                                    .child(
                                        Icon::new(IconName::Info)
                                            .xsmall()
                                            .text_color(p.muted_fg),
                                    ),
                            )
                            .children(display_buttons),
                    )
                    .child(
                        // Right: concise high-frequency controls
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("btn-quality")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Gauge)
                                    .label(tr.quality_short(self.quality_preset))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_quality(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-scale")
                                    .ghost()
                                    .small()
                                    .icon(if self.scale_mode == ScaleMode::Fit {
                                        IconName::Expand
                                    } else {
                                        IconName::Shrink
                                    })
                                    .label(scale_label)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_scale_mode(cx);
                                    })),
                            )
                            .child(
                                {
                                    let btn = Button::new("btn-keys")
                                        .small()
                                        .icon(IconName::Keyboard)
                                        .label(tr.viewer_keys());
                                    if self.show_shortcuts_bar || self.grab_system_keys {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_shortcuts_bar = !this.show_shortcuts_bar;
                                    cx.notify();
                                })),
                            )
                            .child(
                                {
                                    let btn = Button::new("btn-files")
                                        .small()
                                        .icon(IconName::Folder)
                                        .label(files_label);
                                    if self.show_files_panel {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_files_panel(cx);
                                })),
                            )
                            .child(
                                Button::new("btn-idr")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(tr.viewer_keyframe_tip())
                                    .on_click(move |_, _, _| {
                                        handle_idr.request_keyframe();
                                    }),
                            )
                            .child(
                                Button::new("btn-fullscreen")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .icon(if is_fullscreen {
                                        IconName::Minimize2
                                    } else {
                                        IconName::Maximize2
                                    })
                                    .tooltip(tr.viewer_fullscreen_tip(is_fullscreen))
                                    .on_click(|_, window, _| {
                                        window.toggle_fullscreen();
                                    }),
                            )
                            .child(
                                Button::new("btn-collapse-tb")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .icon(IconName::ChevronUp)
                                    .tooltip(tr.viewer_collapse_tip())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toolbar_collapsed = true;
                                        this.show_conn_info = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("btn-disconnect")
                                    .danger()
                                    .small()
                                    .compact()
                                    .icon(IconName::Unplug)
                                    .tooltip(tr.viewer_disconnect_tip())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let fail = this
                                            .transport
                                            .is_none()
                                            .then(|| this.disconnected_reason.clone())
                                            .flatten();
                                        this.cleanup(window, cx);
                                        (on_close_toolbar)(fail, window, cx);
                                    })),
                            ),
                    )
            }))
            .children(
                (!self.toolbar_collapsed && self.show_shortcuts_bar)
                    .then(|| self.render_shortcuts_bar(p, cx)),
            )
            .child(
                // Main body: Interactive remote desktop canvas + optional Files drawer
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .child(
                        {
                            let canvas = div()
                                .id("remote-video-canvas")
                                .relative()
                                .flex_1()
                                .size_full()
                                .track_focus(&self.focus_handle);
                            if self.scale_mode == ScaleMode::Original {
                                canvas.overflow_scroll()
                            } else {
                                canvas
                            }
                        }
                        .on_mouse_move(move |ev: &MouseMoveEvent, _, _| {
                            mouse_pos_move.set(ev.position);
                            if let Some((x_norm, y_norm)) =
                                point_to_norm(ev.position, fitted_move.get())
                            {
                                handle_move
                                    .send_control(ControlMsg::MouseMove { x_norm, y_norm });
                            }
                        })
                        .on_mouse_down(MouseButton::Left, {
                            let h = handle_down.clone();
                            let fb = Rc::clone(&fitted_down);
                            let mp = Rc::clone(&mouse_pos_down);
                            let fc = focus_click.clone();
                            move |ev: &MouseDownEvent, window, cx| {
                                mp.set(ev.position);
                                fc.focus(window, cx);
                                if let Some((x_norm, y_norm)) =
                                    point_to_norm(ev.position, fb.get())
                                {
                                    h.send_control(ControlMsg::MouseMove { x_norm, y_norm });
                                }
                                h.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Left,
                                    down: true,
                                });
                            }
                        })
                        .on_mouse_down(MouseButton::Right, {
                            let h = handle_down.clone();
                            let fb = Rc::clone(&fitted_down);
                            let fc = focus_click.clone();
                            move |ev: &MouseDownEvent, window, cx| {
                                fc.focus(window, cx);
                                if let Some((x_norm, y_norm)) =
                                    point_to_norm(ev.position, fb.get())
                                {
                                    h.send_control(ControlMsg::MouseMove { x_norm, y_norm });
                                }
                                h.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Right,
                                    down: true,
                                });
                            }
                        })
                        .on_mouse_down(MouseButton::Middle, {
                            let h = handle_down;
                            let fc = focus_click;
                            move |_: &MouseDownEvent, window, cx| {
                                fc.focus(window, cx);
                                h.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Middle,
                                    down: true,
                                });
                            }
                        })
                        .on_mouse_up(MouseButton::Left, {
                            let h = handle_up.clone();
                            move |_: &MouseUpEvent, _, _| {
                                h.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Left,
                                    down: false,
                                });
                            }
                        })
                        .on_mouse_up(MouseButton::Right, {
                            let h = handle_up.clone();
                            move |_: &MouseUpEvent, _, _| {
                                h.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Right,
                                    down: false,
                                });
                            }
                        })
                        .on_mouse_up(MouseButton::Middle, move |ev: &MouseUpEvent, _, _| {
                            if let Some(button) = map_mouse_button(ev.button) {
                                handle_up.send_control(ControlMsg::MouseButton {
                                    button,
                                    down: false,
                                });
                            }
                        })
                        .on_scroll(move |ev: &ScrollEvent, _, _| {
                            let (dx, dy) = match ev.delta {
                                ScrollDelta::Lines(pt) => (pt.x, pt.y),
                                ScrollDelta::Pixels(pt) => {
                                    let x: f32 = pt.x.into();
                                    let y: f32 = pt.y.into();
                                    (x / 40.0, y / 40.0)
                                }
                            };
                            handle_wheel.send_control(ControlMsg::MouseWheel { dx, dy });
                        })
                        .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, _| {
                            this.sync_modifiers(ev.modifiers);
                        }))
                        .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, _| {
                            if !this.ime_preedit.is_empty() {
                                return;
                            }
                            if let Some(code) = UnifiedKeyCode::from_gpui_key(&ev.keystroke.key) {
                                this.handle.send_control(ControlMsg::KeyEvent {
                                    code,
                                    down: true,
                                });
                            } else if let Some(ch) = &ev.keystroke.key_char {
                                if !ch.is_empty() {
                                    this.handle.send_control(ControlMsg::TextInput {
                                        text: ch.clone(),
                                    });
                                }
                            }
                        }))
                        .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, _| {
                            if !this.ime_preedit.is_empty() {
                                return;
                            }
                            if let Some(code) = UnifiedKeyCode::from_gpui_key(&ev.keystroke.key) {
                                this.handle.send_control(ControlMsg::KeyEvent {
                                    code,
                                    down: false,
                                });
                            }
                        }))
                        .child(VideoSurfaceElement {
                            image: self.current_frame.clone(),
                            cursor: cursor_overlay,
                            frame_dims: self.frame_dims,
                            scale_mode: self.scale_mode,
                            fitted_bounds_out: Rc::clone(&self.fitted_bounds),
                            ime_handler: Some((self.focus_handle.clone(), self_entity)),
                        })
                        // Floating top-center capsule when fullscreen or manually collapsed
                        .children(self.toolbar_collapsed.then(|| {
                            div()
                                .absolute()
                                .top_2()
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .px_3()
                                        .py_1()
                                        .rounded_full()
                                        .bg(p.secondary)
                                        .border_1()
                                        .border_color(p.border)
                                        .shadow_md()
                                        .child(
                                            div()
                                                .w(px(7.0))
                                                .h(px(7.0))
                                                .rounded_full()
                                                .bg(dot_color),
                                        )
                                        .child(
                                            Label::new(self.hostname.clone())
                                                .text_xs()
                                                .font_medium(),
                                        )
                                        .child(
                                            Label::new(compact_health)
                                                .text_xs()
                                                .text_color(p.muted_fg),
                                        )
                                        .child(
                                            Button::new("btn-pill-expand")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::ChevronDown)
                                                .label(tr.viewer_expand_toolbar())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toolbar_collapsed = false;
                                                    cx.notify();
                                                })),
                                        )
                                        .children(is_fullscreen.then(|| {
                                            Button::new("btn-pill-exit-full")
                                                .ghost()
                                                .xsmall()
                                                .compact()
                                                .icon(IconName::Minimize2)
                                                .tooltip(tr.viewer_fullscreen_tip(true))
                                                .on_click(|_, window, _| {
                                                    window.toggle_fullscreen();
                                                })
                                        }))
                                        .child(
                                            Button::new("btn-pill-disconnect")
                                                .danger()
                                                .xsmall()
                                                .compact()
                                                .icon(IconName::Unplug)
                                                .tooltip(tr.viewer_disconnect_tip())
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.cleanup(window, cx);
                                                        (on_close_pill)(None, window, cx);
                                                    },
                                                )),
                                        ),
                                )
                        }))
                        // Connection details popover
                        .children(
                            (!self.toolbar_collapsed && self.show_conn_info)
                                .then(|| self.render_conn_info_popover(p, cx)),
                        )
                        // Subtle dismissible toast notice (errors / transfer feedback)
                        .children(self.notice_banner.clone().map(|notice| {
                            div()
                                .absolute()
                                .bottom_3()
                                .right_3()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1p5()
                                .rounded_lg()
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.border)
                                .shadow_md()
                                .child(Icon::new(IconName::Info).xsmall().text_color(p.primary))
                                .child(Label::new(notice).text_xs())
                                .child(
                                    Button::new("btn-dismiss-notice")
                                        .ghost()
                                        .xsmall()
                                        .compact()
                                        .icon(IconName::X)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.notice_banner = None;
                                            cx.notify();
                                        })),
                                )
                        }))
                        // Auto-reconnect banner
                        .children(
                            self.reconnecting
                                .as_ref()
                                .map(|(attempt, delay_secs, reason)| {
                                    let h_now = handle_reconn.clone();
                                    let on_cancel = Rc::clone(&on_close_banner);
                                    div()
                                        .absolute()
                                        .top_4()
                                        .left_4()
                                        .px_4()
                                        .py_3()
                                        .rounded_lg()
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.warning)
                                        .shadow_lg()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            Icon::new(IconName::CircleAlert)
                                                .small()
                                                .text_color(p.warning),
                                        )
                                        .child(
                                            Label::new(tr.reconnecting_banner(
                                                *attempt,
                                                *delay_secs,
                                                reason,
                                            ))
                                            .text_xs(),
                                        )
                                        .child(
                                            Button::new("btn-reconn-now")
                                                .primary()
                                                .small()
                                                .label(tr.reconnect_now())
                                                .on_click(move |_, _, _| {
                                                    h_now.reconnect_now();
                                                }),
                                        )
                                        .child(
                                            Button::new("btn-reconn-cancel")
                                                .outline()
                                                .small()
                                                .label(tr.cancel())
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.cleanup(window, cx);
                                                        (on_cancel)(None, window, cx);
                                                    },
                                                )),
                                        )
                                }),
                        )
                        // Prominent disconnected overlay (e.g. PIN rejected or host disconnected)
                        .children(
                            (self.reconnecting.is_none())
                                .then(|| self.disconnected_reason.clone())
                                .flatten()
                                .map(|reason| {
                                    let on_back = Rc::clone(&on_close_disconn);
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .bg(rgba(0x00000088))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .items_center()
                                                .gap_3()
                                                .max_w(px(460.0))
                                                .px_6()
                                                .py_5()
                                                .rounded_xl()
                                                .bg(p.bg)
                                                .border_1()
                                                .border_color(p.danger)
                                                .shadow_lg()
                                                .child(
                                                    Icon::new(IconName::CircleAlert)
                                                        .large()
                                                        .text_color(p.danger),
                                                )
                                                .child(
                                                    Label::new(tr.pick(
                                                        "无法建立或维持连接",
                                                        "Connection Ended",
                                                    ))
                                                    .text_base()
                                                    .font_semibold(),
                                                )
                                                .child(
                                                    Label::new(reason)
                                                        .text_xs()
                                                        .text_color(p.muted_fg),
                                                )
                                                .child(
                                                    Button::new("btn-disconn-back")
                                                        .primary()
                                                        .small()
                                                        .label(tr.pick(
                                                            "返回设备列表",
                                                            "Back to Devices",
                                                        ))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                let fail = this
                                                                    .transport
                                                                    .is_none()
                                                                    .then(|| {
                                                                        this.disconnected_reason
                                                                            .clone()
                                                                    })
                                                                    .flatten();
                                                                this.cleanup(window, cx);
                                                                (on_back)(fail, window, cx);
                                                            },
                                                        )),
                                                ),
                                        )
                                }),
                        )
                        // Native Chinese IME preedit badge
                        .children((!self.ime_preedit.is_empty()).then(|| {
                            div()
                                .absolute()
                                .bottom_3()
                                .left_3()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.primary)
                                .shadow_md()
                                .child(
                                    Label::new(format!(
                                        "{}: {}",
                                        tr.ime_prefix(),
                                        self.ime_preedit
                                    ))
                                    .text_sm(),
                                )
                        })),
                    )
                    .children(
                        self.show_files_panel
                            .then(|| self.render_files_drawer(p, cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        fit_aspect_bounds, format_bytes, join_remote_path, original_scale_bounds, point_to_norm,
    };
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn fit_aspect_letterboxes_correctly() {
        let container = Bounds {
            origin: point(px(0.0), px(40.0)),
            size: size(px(2000.0), px(1000.0)),
        };
        let fitted = fit_aspect_bounds(container, 1920, 1080);
        let fw: f32 = fitted.size.width.into();
        let fh: f32 = fitted.size.height.into();
        let fx: f32 = fitted.origin.x.into();
        let fy: f32 = fitted.origin.y.into();
        assert!((fh - 1000.0).abs() < 0.1);
        assert!((fw - 1777.78).abs() < 0.5);
        assert!((fx - (2000.0 - fw) * 0.5).abs() < 0.1);
        assert!((fy - 40.0).abs() < 0.1);

        let (nx, ny) = point_to_norm(point(px(1000.0), px(540.0)), fitted).unwrap();
        assert!((nx - 0.5).abs() < 0.01);
        assert!((ny - 0.5).abs() < 0.01);

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(join_remote_path(r"C:\Users\gewei", "docs"), r"C:\Users\gewei\docs");
        assert_eq!(join_remote_path("/home/gewei/", "docs"), "/home/gewei/docs");
        assert_eq!(join_remote_path("/", "docs"), "/docs");

        let orig = original_scale_bounds(container, 1920, 1080);
        let ow: f32 = orig.size.width.into();
        let oh: f32 = orig.size.height.into();
        assert!((ow - 1920.0).abs() < 0.1);
        assert!((oh - 1080.0).abs() < 0.1);
    }
}
