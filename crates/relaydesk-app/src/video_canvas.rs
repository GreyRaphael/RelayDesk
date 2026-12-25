use crate::i18n::Tr;
use crate::key_grab::{SystemKeyGrabber, send_shortcut, supports_os_key_grab};
use crate::terminal_view::{
    RemoteTerminalState, TERM_CHAR_WIDTH_PX, TERM_LINE_HEIGHT_PX, calc_grid_size,
    render_terminal_header,
};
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
    tunnel::TunnelRuleInfo,
    viewer::{QualityPreset, ViewerEvent, ViewerHandle},
};
use relaydesk_proto::{
    ControlMsg, DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry,
    MouseButton as ProtoMouseButton, UnifiedKeyCode,
};
use std::cell::Cell;
use std::ops::Range;
use std::path::PathBuf;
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

/// Pick the remote resolution mode that best matches the viewer's physical display size
/// `(target_w, target_h)`, preferring exact match, matching aspect ratio, and highest pixel area
/// that fits within the viewer display.
pub fn choose_best_resolution(
    modes: &[DisplayResolution],
    target_w: u32,
    target_h: u32,
) -> Option<DisplayResolution> {
    if modes.is_empty() || target_w == 0 || target_h == 0 {
        return None;
    }
    if let Some(&exact) = modes
        .iter()
        .find(|m| m.width == target_w && m.height == target_h)
    {
        return Some(exact);
    }

    let target_ratio = target_w as f64 / target_h as f64;
    let target_area = (target_w as f64) * (target_h as f64);

    let fitting: Vec<DisplayResolution> = modes
        .iter()
        .copied()
        .filter(|m| m.width <= target_w && m.height <= target_h && m.width >= 640 && m.height >= 480)
        .collect();
    let pool: &[DisplayResolution] = if !fitting.is_empty() { &fitting } else { modes };

    pool.iter()
        .copied()
        .max_by(|a, b| {
            let score = |m: DisplayResolution| -> f64 {
                let mw = m.width.max(1) as f64;
                let mh = m.height.max(1) as f64;
                let area = mw * mh;
                let coverage = (area / target_area).min(target_area / area);
                let aspect_diff = ((mw / mh) - target_ratio).abs();
                coverage * 100.0 - aspect_diff * 45.0
            };
            score(*a)
                .partial_cmp(&score(*b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// Computes 1:1 physical-pixel rectangle centered inside `container` (or pinned at origin when larger).
pub fn original_scale_bounds(
    container: Bounds<Pixels>,
    src_w: u32,
    src_h: u32,
    scale_factor: f32,
) -> Bounds<Pixels> {
    if src_w == 0 || src_h == 0 {
        return container;
    }
    let sf = scale_factor.max(1.0);
    let cw: f32 = container.size.width.into();
    let ch: f32 = container.size.height.into();
    let w = (src_w as f32) / sf;
    let h = (src_h as f32) / sf;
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
                let sf = window.scale_factor().max(1.0);
                style.size.width = px((self.frame_dims.0.max(1) as f32) / sf).into();
                style.size.height = px((self.frame_dims.1.max(1) as f32) / sf).into();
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
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let fitted = match self.scale_mode {
            ScaleMode::Fit => fit_aspect_bounds(bounds, self.frame_dims.0, self.frame_dims.1),
            ScaleMode::Original => original_scale_bounds(
                bounds,
                self.frame_dims.0,
                self.frame_dims.1,
                window.scale_factor(),
            ),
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

/// Transparent GPUI overlay element inside the terminal screen that:
/// 1. Registers `RemoteViewerView` as the active platform IME input handler while the terminal has focus.
/// 2. Measures the actual viewport bounds and monospace advance width, dynamically resizing the PTY
///    so the bottom prompt row is never clipped on any window size or DPI scale.
struct TerminalSurfaceElement {
    focus_handle: FocusHandle,
    entity: Entity<RemoteViewerView>,
    mono_font: SharedString,
    current_grid: (u16, u16),
    char_width_out: Rc<Cell<f32>>,
}

impl Element for TerminalSurfaceElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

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
        style.position = Position::Absolute;
        style.inset.top = px(0.0).into();
        style.inset.left = px(0.0).into();
        style.inset.right = px(0.0).into();
        style.inset.bottom = px(0.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let w: f32 = bounds.size.width.into();
        let h: f32 = bounds.size.height.into();
        if w > 32.0 && h > TERM_LINE_HEIGHT_PX {
            let font_size = window.rem_size() * 0.75;
            let font_id = window
                .text_system()
                .resolve_font(&font(self.mono_font.clone()));
            let char_w = window
                .text_system()
                .advance(font_id, font_size, 'M')
                .map(|sz| f32::from(sz.width))
                .unwrap_or(TERM_CHAR_WIDTH_PX)
                .max(4.5);
            self.char_width_out.set(char_w);
            let next_grid = calc_grid_size(w, h, char_w, TERM_LINE_HEIGHT_PX);
            if next_grid != self.current_grid {
                let entity = self.entity.clone();
                let (cols, rows) = next_grid;
                window.defer(cx, move |_window, cx| {
                    entity.update(cx, |view, cx| {
                        if view.terminal.open && view.terminal.resize_to(cols, rows, &view.handle) {
                            cx.notify();
                        }
                    });
                });
            }
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );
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

    // Multi-monitor & resolution state
    displays: Vec<DisplayInfo>,
    active_display: u32,
    available_modes: Vec<DisplayResolution>,
    remote_is_headless: bool,
    initial_remote_res: Option<(u32, u32)>,
    auto_adapted_headless: bool,
    resolution_switching: bool,
    show_resolution_menu: bool,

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
    renaming_path: Option<String>,
    file_conflict: FileConflictPolicy,
    local_download_dir: PathBuf,
    new_folder_input: Entity<InputState>,
    _mkdir_enter_sub: Subscription,
    rename_input: Entity<InputState>,
    _rename_enter_sub: Subscription,
    transfers: Vec<TransferRow>,

    // Native remote terminal & TCP tunnel state
    terminal: RemoteTerminalState,
    terminal_char_width: Rc<Cell<f32>>,
    _term_blur_sub: Subscription,
    show_tunnels_panel: bool,
    tunnels: Vec<TunnelRuleInfo>,
    tunnel_local_port_input: Entity<InputState>,
    tunnel_remote_host_input: Entity<InputState>,
    tunnel_remote_port_input: Entity<InputState>,
    _tunnel_enter_sub: Subscription,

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
        let rename_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr.pick("输入新名称后回车...", "New name..."))
        });
        let rename_enter_sub =
            cx.subscribe_in(&rename_input, window, |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.commit_rename_entry(window, cx);
                }
            });

        let tunnel_local_port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr.pick("本地端口", "Local")));
        let tunnel_remote_host_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value("127.0.0.1")
        });
        let tunnel_remote_port_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr.pick("远端端口", "Remote")));
        let tunnel_enter_sub = cx.subscribe_in(
            &tunnel_remote_port_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_add_tunnel(window, cx);
                }
            },
        );
        let terminal = RemoteTerminalState::new(cx.focus_handle());
        let term_blur_sub = cx.on_blur(&terminal.focus_handle, window, |this, _window, cx| {
            if !this.ime_preedit.is_empty() {
                this.ime_preedit.clear();
                cx.notify();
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
                                view.initial_remote_res = None;
                                view.auto_adapted_headless = false;
                                view.resolution_switching = false;
                                view.available_modes.clear();
                                view.remote_is_headless = false;
                                view.reconnecting = None;
                                view.disconnected_reason = None;
                                view.notice_banner = None;
                                if view.terminal.open && view.terminal.closed_notice.is_none() {
                                    view.terminal.open_or_reconnect(&view.handle);
                                }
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
                                modes,
                                is_headless,
                            } => {
                                let (current_width, current_height) = displays
                                    .iter()
                                    .find(|d| d.index == active_index)
                                    .map(|d| (d.width, d.height))
                                    .unwrap_or(view.frame_dims);
                                view.displays = displays;
                                view.active_display = active_index;
                                view.available_modes = modes;
                                view.remote_is_headless = is_headless;
                                if current_width > 0 && current_height > 0 {
                                    view.initial_remote_res
                                        .get_or_insert((current_width, current_height));
                                }

                                // Auto-upgrade headless Win10 hosts stuck at tiny default modes
                                // (e.g. 1024x768 or 800x600) when the viewer runs on a larger
                                // 1080p/2K/4K screen and the host driver supports a better mode.
                                if !view.auto_adapted_headless
                                    && is_headless
                                    && (current_width <= 1280 || current_height <= 800)
                                {
                                    view.auto_adapted_headless = true;
                                    let (vw, vh) = Self::viewer_physical_display_size(window, cx);
                                    if vw >= 1600 && vh >= 900 {
                                        let cur_area =
                                            (current_width as u64) * (current_height as u64);
                                        if let Some(best) =
                                            choose_best_resolution(&view.available_modes, vw, vh)
                                        {
                                            let best_area =
                                                (best.width as u64) * (best.height as u64);
                                            if best_area > cur_area {
                                                tracing::info!(
                                                    from_w = current_width,
                                                    from_h = current_height,
                                                    to_w = best.width,
                                                    to_h = best.height,
                                                    viewer_w = vw,
                                                    viewer_h = vh,
                                                    "auto-adapting headless remote display resolution"
                                                );
                                                view.resolution_switching = true;
                                                view.handle.set_resolution(best.width, best.height);
                                            } else {
                                                view.notice_banner = Some(if tr.is_zh() {
                                                    format!(
                                                        "远端无头主机驱动仅提供 {current_width}×{current_height}，点击工具栏分辨率可查看提升指引"
                                                    )
                                                } else {
                                                    format!(
                                                        "Headless host driver only exposes {current_width}×{current_height}; click Resolution in toolbar for tips"
                                                    )
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                            ViewerEvent::ResolutionChanged {
                                ok,
                                width,
                                height,
                                error,
                            } => {
                                view.resolution_switching = false;
                                if ok {
                                    if width > 0 && height > 0 {
                                        view.frame_dims = (width, height);
                                    }
                                    view.notice_banner = Some(if tr.is_zh() {
                                        format!("远端分辨率已切换为 {width}×{height}")
                                    } else {
                                        format!("Remote resolution switched to {width}×{height}")
                                    });
                                } else {
                                    let detail = error.unwrap_or_else(|| "unsupported mode".into());
                                    view.notice_banner = Some(if tr.is_zh() {
                                        format!("切换远端分辨率失败：{detail}")
                                    } else {
                                        format!("Failed to change resolution: {detail}")
                                    });
                                }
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
                            ViewerEvent::TerminalOutput { id, data } => {
                                for reply in view.terminal.on_output(id, &data) {
                                    view.handle.terminal_input(id, reply);
                                }
                            }
                            ViewerEvent::TerminalClosed {
                                id,
                                exit_code,
                                error,
                            } => {
                                view.terminal.on_closed(id, exit_code, error);
                            }
                            ViewerEvent::TunnelsUpdated(rules) => {
                                view.tunnels = rules;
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
            available_modes: Vec::new(),
            remote_is_headless: false,
            initial_remote_res: None,
            auto_adapted_headless: false,
            resolution_switching: false,
            show_resolution_menu: false,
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
            renaming_path: None,
            file_conflict: FileConflictPolicy::Rename,
            local_download_dir: default_downloads_dir(),
            new_folder_input,
            _mkdir_enter_sub: mkdir_enter_sub,
            rename_input,
            _rename_enter_sub: rename_enter_sub,
            transfers: Vec::new(),
            terminal,
            terminal_char_width: Rc::new(Cell::new(TERM_CHAR_WIDTH_PX)),
            _term_blur_sub: term_blur_sub,
            show_tunnels_panel: false,
            tunnels: Vec::new(),
            tunnel_local_port_input,
            tunnel_remote_host_input,
            tunnel_remote_port_input,
            _tunnel_enter_sub: tunnel_enter_sub,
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
        if self.terminal.open && self.terminal.full_mode {
            self.canvas_focused = false;
            self.terminal.focus_handle.focus(window, cx);
            self.handle.set_stream_paused(true);
        } else {
            self.canvas_focused = true;
            self.focus_handle.focus(window, cx);
            self.handle.set_stream_paused(false);
        }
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

    fn viewer_physical_display_size(window: &Window, cx: &App) -> (u32, u32) {
        let sf = window.scale_factor().max(1.0);
        if let Some(disp) = window.display(cx).or_else(|| cx.primary_display()) {
            let b = disp.bounds();
            let w = (f32::from(b.size.width) * sf).round().max(640.0) as u32;
            let h = (f32::from(b.size.height) * sf).round().max(480.0) as u32;
            return (w, h);
        }
        let vp = window.viewport_size();
        let w = (f32::from(vp.width) * sf).round().max(1280.0) as u32;
        let h = (f32::from(vp.height) * sf).round().max(720.0) as u32;
        (w, h)
    }

    fn request_remote_resolution(&mut self, width: u32, height: u32, cx: &mut Context<Self>) {
        self.resolution_switching = true;
        self.show_resolution_menu = false;
        self.handle.set_resolution(width, height);
        cx.notify();
    }

    fn toggle_resolution_menu(&mut self, cx: &mut Context<Self>) {
        self.show_resolution_menu = !self.show_resolution_menu;
        if self.show_resolution_menu {
            self.show_conn_info = false;
            self.show_tunnels_panel = false;
            self.handle.select_display(self.active_display);
        }
        cx.notify();
    }

    fn toggle_tunnels_panel(&mut self, cx: &mut Context<Self>) {
        self.show_tunnels_panel = !self.show_tunnels_panel;
        if self.show_tunnels_panel {
            self.show_conn_info = false;
            self.show_resolution_menu = false;
        }
        cx.notify();
    }

    fn submit_add_tunnel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tr = Tr(self.language);
        let local_raw = self.tunnel_local_port_input.read(cx).value().trim().to_string();
        let host_raw = self.tunnel_remote_host_input.read(cx).value().trim().to_string();
        let remote_raw = self.tunnel_remote_port_input.read(cx).value().trim().to_string();

        let Ok(local_port) = local_raw.parse::<u16>() else {
            self.notice_banner = Some(
                tr.pick("请输入有效的本地端口号 (1-65535)", "Enter a valid local port (1-65535)")
                    .to_string(),
            );
            cx.notify();
            return;
        };
        let Ok(remote_port) = remote_raw.parse::<u16>() else {
            self.notice_banner = Some(
                tr.pick("请输入有效的远端端口号 (1-65535)", "Enter a valid remote port (1-65535)")
                    .to_string(),
            );
            cx.notify();
            return;
        };
        if local_port == 0 || remote_port == 0 {
            self.notice_banner = Some(
                tr.pick("端口号必须在 1-65535 之间", "Ports must be between 1 and 65535")
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let target_host = if host_raw.is_empty() {
            "127.0.0.1".to_string()
        } else {
            host_raw
        };

        self.handle.add_tunnel(local_port, target_host, remote_port);
        self.tunnel_local_port_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
        });
        self.tunnel_remote_port_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
        });
        cx.notify();
    }

    fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal.open {
            let was_full = self.terminal.full_mode;
            self.terminal.close(&self.handle);
            if was_full {
                self.handle.set_stream_paused(false);
            }
            self.focus_handle.focus(window, cx);
        } else {
            self.terminal.open_or_reconnect(&self.handle);
            self.terminal.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn toggle_terminal_full(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_full = !self.terminal.full_mode;
        self.terminal.set_full_mode(next_full, &self.handle);
        self.handle.set_stream_paused(next_full);
        self.terminal.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn cycle_file_conflict(&mut self, cx: &mut Context<Self>) {
        self.file_conflict = match self.file_conflict {
            FileConflictPolicy::Rename => FileConflictPolicy::Overwrite,
            FileConflictPolicy::Overwrite => FileConflictPolicy::Skip,
            FileConflictPolicy::Skip => FileConflictPolicy::Rename,
        };
        cx.notify();
    }

    fn file_conflict_label(&self) -> &'static str {
        let tr = Tr(self.language);
        match self.file_conflict {
            FileConflictPolicy::Rename => tr.pick("同名重命名", "Rename"),
            FileConflictPolicy::Overwrite => tr.pick("同名覆盖", "Overwrite"),
            FileConflictPolicy::Skip => tr.pick("同名跳过", "Skip"),
        }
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

    fn set_key_grab(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.grab_system_keys = active;
        if active {
            // Clicking the Switch moves focus off the video canvas and fires `on_blur`,
            // which sets `canvas_focused = false`; immediately restore canvas focus so
            // `SystemKeyGrabber` actually activates right away.
            self.canvas_focused = true;
            self.focus_handle.focus(window, cx);
        }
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

        div()
            .flex()
            .flex_row()
            .flex_wrap()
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
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::Keyboard).xsmall().text_color(p.muted_fg))
                    .child(
                        Label::new(tr.send_shortcut())
                            .text_xs()
                            .text_color(p.muted_fg),
                    )
                    .children(shortcuts.iter().enumerate().map(|(idx, (label, keys))| {
                        let label_name = *label;
                        let seq: Vec<UnifiedKeyCode> = keys.to_vec();
                        Button::new(("sc-btn", idx))
                            .outline()
                            .xsmall()
                            .label(label_name)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                tracing::info!(shortcut = label_name, "sending remote shortcut");
                                this.release_modifiers();
                                send_shortcut(&this.handle, &seq);
                                this.focus_handle.focus(window, cx);
                            }))
                    }))
                    .child(
                        Button::new("sc-cad")
                            .outline()
                            .xsmall()
                            .icon(IconName::Shield)
                            .label("Ctrl+Alt+Del")
                            .on_click(cx.listener(|this, _, window, cx| {
                                tracing::info!("sending remote Ctrl+Alt+Del");
                                this.release_modifiers();
                                this.handle.send_control(ControlMsg::SendCtrlAltDel);
                                this.focus_handle.focus(window, cx);
                            })),
                    ),
            )
            .children(supports_os_key_grab().then(|| {
                Switch::new("sw-grab-keys")
                    .checked(self.grab_system_keys)
                    .label(tr.grab_system_keys())
                    .on_click(cx.listener(|this, checked: &bool, window, cx| {
                        this.set_key_grab(*checked, window, cx);
                    }))
            }))
    }

    fn render_resolution_popover(
        &self,
        p: ViewerPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tr = Tr(self.language);
        let (local_w, local_h) = Self::viewer_physical_display_size(window, cx);
        let best_match = choose_best_resolution(&self.available_modes, local_w, local_h)
            .unwrap_or(DisplayResolution {
                width: local_w,
                height: local_h,
            });
        let (cur_w, cur_h) = self.frame_dims;
        let max_avail_w = self
            .available_modes
            .iter()
            .map(|m| m.width)
            .max()
            .unwrap_or(cur_w);
        let max_avail_h = self
            .available_modes
            .iter()
            .map(|m| m.height)
            .max()
            .unwrap_or(cur_h);
        let headless_driver_capped =
            self.remote_is_headless && max_avail_w <= 1280 && max_avail_h <= 1024;
        let restore_opt = self
            .initial_remote_res
            .filter(|&(iw, ih)| iw != cur_w || ih != cur_h);

        let mut list_modes = self.available_modes.clone();
        if list_modes.is_empty() && cur_w > 0 && cur_h > 0 {
            list_modes.push(DisplayResolution {
                width: cur_w,
                height: cur_h,
            });
        }

        div()
            .absolute()
            .top_2()
            .right_3()
            .w(px(276.0))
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
                            .child(Icon::new(IconName::Monitor).xsmall().text_color(p.primary))
                            .child(Label::new(tr.resolution_title()).text_xs().font_semibold()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("btn-refresh-res")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::RefreshCw)
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.handle.select_display(this.active_display);
                                    })),
                            )
                            .child(
                                Button::new("btn-close-res")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_resolution_menu = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                Button::new("btn-match-local-res")
                    .primary()
                    .small()
                    .icon(IconName::Expand)
                    .label(tr.resolution_match_local(best_match.width, best_match.height))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_remote_resolution(best_match.width, best_match.height, cx);
                    })),
            )
            .children(restore_opt.map(|(iw, ih)| {
                Button::new("btn-restore-res")
                    .outline()
                    .xsmall()
                    .label(tr.resolution_restore(iw, ih))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_remote_resolution(iw, ih, cx);
                    }))
            }))
            .children(self.resolution_switching.then(|| {
                Label::new(tr.resolution_switching())
                    .text_xs()
                    .text_color(p.muted_fg)
            }))
            .child(
                div()
                    .id("res-modes-scroll")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .children(list_modes.into_iter().enumerate().map(|(idx, mode)| {
                        let active = mode.width == cur_w && mode.height == cur_h;
                        let tag = match (mode.width, mode.height) {
                            (3840, 2160) => " · 4K",
                            (2560, 1440) => " · 2K",
                            (1920, 1080) => " · 1080P",
                            (1280, 720) => " · 720P",
                            _ => "",
                        };
                        let label = format!("{} × {}{}", mode.width, mode.height, tag);
                        let mut btn = Button::new(("res-mode", idx)).xsmall().label(label);
                        btn = if active {
                            btn.secondary().icon(IconName::Check)
                        } else {
                            btn.ghost()
                        };
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.request_remote_resolution(mode.width, mode.height, cx);
                        }))
                    })),
            )
            .children(headless_driver_capped.then(|| {
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_1p5()
                    .p_2()
                    .rounded_md()
                    .bg(p.secondary)
                    .border_1()
                    .border_color(p.warning)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .xsmall()
                            .text_color(p.warning),
                    )
                    .child(
                        Label::new(tr.resolution_headless_hint())
                            .text_xs()
                            .text_color(p.muted_fg),
                    )
            }))
    }

    fn render_tunnels_popover(
        &self,
        p: ViewerPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tr = Tr(self.language);
        div()
            .absolute()
            .top_2()
            .right_3()
            .w(px(360.0))
            .p_3()
            .gap_2p5()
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
                            .child(
                                Icon::new(IconName::ArrowLeftRight)
                                    .xsmall()
                                    .text_color(p.primary),
                            )
                            .child(
                                Label::new(tr.pick("TCP 端口转发隧道", "TCP Port Tunnels"))
                                    .text_xs()
                                    .font_semibold(),
                            ),
                    )
                    .child(
                        Button::new("btn-close-tunnels")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_tunnels_panel = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().w(px(78.0)).child(Input::new(&self.tunnel_local_port_input)))
                    .child(Label::new("→").text_xs().text_color(p.muted_fg))
                    .child(div().flex_1().child(Input::new(&self.tunnel_remote_host_input)))
                    .child(Label::new(":").text_xs().text_color(p.muted_fg))
                    .child(div().w(px(76.0)).child(Input::new(&self.tunnel_remote_port_input)))
                    .child(
                        Button::new("btn-add-tunnel")
                            .primary()
                            .small()
                            .label(tr.pick("开启", "Add"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_tunnel(window, cx);
                            })),
                    ),
            )
            .child(if self.tunnels.is_empty() {
                div()
                    .px_2p5()
                    .py_3()
                    .rounded_md()
                    .bg(p.secondary)
                    .child(
                        Label::new(tr.pick(
                            "例：本地 8080 → 127.0.0.1:80，通过当前连接转发远端内网 TCP 端口。",
                            "e.g. Local 8080 → 127.0.0.1:80 to forward remote TCP ports over this session.",
                        ))
                        .text_xs()
                        .text_color(p.muted_fg),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .children(self.tunnels.iter().enumerate().map(|(idx, rule)| {
                        let rid = rule.rule_id;
                        let h = self.handle.clone();
                        let mapping = format!(
                            "127.0.0.1:{} → {}:{}",
                            rule.local_port, rule.target_host, rule.target_port
                        );
                        let stats = format!(
                            "{} conn · ↑{} · ↓{}",
                            rule.active_conns,
                            format_bytes(rule.bytes_up),
                            format_bytes(rule.bytes_down)
                        );
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(p.secondary)
                            .border_1()
                            .border_color(p.border)
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .w(px(6.0))
                                                    .h(px(6.0))
                                                    .rounded_full()
                                                    .bg(p.success),
                                            )
                                            .child(Label::new(mapping).text_xs().font_medium()),
                                    )
                                    .child(
                                        Label::new(stats)
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    ),
                            )
                            .child(
                                Button::new(("btn-rm-tunnel", idx))
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::X)
                                    .tooltip(tr.pick("停止转发", "Stop tunnel"))
                                    .on_click(move |_, _, _| {
                                        h.remove_tunnel(rid);
                                    }),
                            )
                    }))
                    .into_any_element()
            })
    }

    fn render_terminal_panel(
        &self,
        p: ViewerPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tr = Tr(self.language);
        let mono_font = cx.theme().mono_font_family.clone();
        let rows = self.terminal.render_screen_rows(mono_font.clone());
        let term_focus = self.terminal.focus_handle.clone();
        let term_focus_click = term_focus.clone();
        let term_focus_rclick = term_focus.clone();
        let term_focused = term_focus.is_focused(window);
        let self_entity = cx.entity();

        let container = div()
            .id("remote-terminal-panel")
            .flex()
            .flex_col()
            .w_full()
            .bg(rgb(0x0f1218))
            .border_t_1()
            .border_color(if term_focused { p.primary } else { p.border })
            .track_focus(&term_focus);

        let container = if self.terminal.full_mode {
            container.flex_1().h_full()
        } else {
            container.h(px(310.0))
        };

        container
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                term_focus_click.focus(window, cx);
            })
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                term_focus_rclick.focus(window, cx);
            })
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(pt) => pt.y.round() as i32,
                    ScrollDelta::Pixels(pt) => (f32::from(pt.y) / TERM_LINE_HEIGHT_PX).round() as i32,
                };
                if dy != 0 {
                    this.terminal.scroll_lines(dy);
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if !this.ime_preedit.is_empty() {
                    return;
                }
                let mods = ev.keystroke.modifiers;
                let key = ev.keystroke.key.as_str();
                // Ctrl+Shift+V or Shift+Insert paste / Ctrl+Shift+C copy inside terminal
                if (mods.control && mods.shift && key.eq_ignore_ascii_case("v"))
                    || (mods.shift && !mods.control && !mods.alt && key == "insert")
                {
                    if let Some(item) = cx.read_from_clipboard() {
                        if let Some(txt) = item.text() {
                            let bytes = this.terminal.encode_paste_bytes(&txt);
                            this.handle.terminal_input(this.terminal.id, bytes);
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                if mods.control && mods.shift && key.eq_ignore_ascii_case("c") {
                    let txt = this.terminal.visible_plain_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(txt));
                    cx.stop_propagation();
                    return;
                }
                if let Some(bytes) = this.terminal.key_event_to_bytes(ev) {
                    this.handle.terminal_input(this.terminal.id, bytes);
                    cx.stop_propagation();
                }
            }))
            .child(render_terminal_header(
                self.language,
                self.terminal.full_mode,
                self.terminal.cols,
                self.terminal.rows,
                self.terminal.title(),
                self.terminal.closed_notice.as_deref(),
                cx.listener(|this, _, window, cx| {
                    if let Some(item) = cx.read_from_clipboard() {
                        if let Some(txt) = item.text() {
                            let bytes = this.terminal.encode_paste_bytes(&txt);
                            this.handle.terminal_input(this.terminal.id, bytes);
                        }
                    }
                    this.terminal.focus_handle.focus(window, cx);
                }),
                cx.listener(|this, _, window, cx| {
                    let txt = this.terminal.visible_plain_text();
                    cx.write_to_clipboard(ClipboardItem::new_string(txt));
                    let tr = Tr(this.language);
                    this.notice_banner = Some(tr.copied().to_string());
                    this.terminal.focus_handle.focus(window, cx);
                    cx.notify();
                }),
                cx.listener(|this, _, window, cx| {
                    this.terminal.open_or_reconnect(&this.handle);
                    this.terminal.focus_handle.focus(window, cx);
                    cx.notify();
                }),
                cx.listener(|this, _, window, cx| {
                    this.toggle_terminal_full(window, cx);
                }),
                cx.listener(|this, _, window, cx| {
                    this.toggle_terminal(window, cx);
                }),
                cx,
            ))
            .child(
                div()
                    .id("remote-terminal-screen")
                    .relative()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .px_2p5()
                    .py_1p5()
                    .overflow_hidden()
                    .child(
                        // Unpadded content box so `TerminalSurfaceElement`'s `absolute; inset: 0`
                        // measures the exact row rendering area (excluding outer padding) and
                        // aligns IME `bounds_for_range` with row 0 / col 0.
                        div()
                            .relative()
                            .flex_1()
                            .w_full()
                            .h_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(TerminalSurfaceElement {
                                focus_handle: term_focus,
                                entity: self_entity,
                                mono_font,
                                current_grid: (self.terminal.cols, self.terminal.rows),
                                char_width_out: Rc::clone(&self.terminal_char_width),
                            })
                            .children(rows),
                    )
                    .children(
                        (!self.terminal.has_received_output && self.terminal.closed_notice.is_none())
                            .then(|| {
                                div()
                                    .absolute()
                                    .top_2()
                                    .left_3()
                                    .child(
                                        Label::new(tr.pick(
                                            "正在启动远端终端...",
                                            "Starting remote shell...",
                                        ))
                                        .text_xs()
                                        .text_color(rgb(0x9ca3af)),
                                    )
                            }),
                    )
                    .children(self.terminal.closed_notice.clone().map(|err| {
                        div()
                            .absolute()
                            .bottom_2()
                            .left_3()
                            .right_3()
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x1f1720))
                            .border_1()
                            .border_color(p.warning)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(format!(
                                    "{}: {err}",
                                    tr.pick("终端已结束", "Terminal exited")
                                ))
                                .text_xs()
                                .text_color(rgb(0xfde68a)),
                            )
                            .child(
                                Button::new("btn-term-banner-restart")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label(tr.pick("重开", "Restart"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.terminal.open_or_reconnect(&this.handle);
                                        this.terminal.focus_handle.focus(window, cx);
                                        cx.notify();
                                    })),
                            )
                    }))
                    .children((term_focused && !self.ime_preedit.is_empty()).then(|| {
                        div()
                            .absolute()
                            .bottom_2()
                            .left_3()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.primary)
                            .shadow_md()
                            .child(
                                Label::new(format!("{}: {}", tr.ime_prefix(), self.ime_preedit))
                                    .text_xs(),
                            )
                    })),
            )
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

    fn pick_and_upload_paths(&mut self, directories: bool, cx: &mut Context<Self>) {
        let tr = Tr(self.language);
        let prompt = if directories {
            tr.pick("选择要上传的文件夹", "Upload folder to remote machine")
        } else {
            tr.pick("选择要上传到远端的文件", "Upload files to remote machine")
        };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: true,
            prompt: Some(prompt.into()),
        });
        let handle = self.handle.clone();
        let dest_dir = self.remote_dir.clone();
        let conflict = self.file_conflict;
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let count = paths.len();
                for path in paths {
                    handle.upload_path(path, dest_dir.clone(), conflict);
                }
                if count > 0 {
                    let _ = weak.update(cx, |this, cx| {
                        let tr = Tr(this.language);
                        this.notice_banner = Some(if tr.is_zh() {
                            format!("已加入上传队列（{count} 项）")
                        } else {
                            format!("Queued {count} item(s) for upload")
                        });
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn upload_dropped_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let dest_dir = self.remote_dir.clone();
        let conflict = self.file_conflict;
        for path in paths {
            self.handle.upload_path(path.clone(), dest_dir.clone(), conflict);
        }
        let tr = Tr(self.language);
        let count = paths.len();
        self.notice_banner = Some(if tr.is_zh() {
            format!("拖拽上传已开始（{count} 项）")
        } else {
            format!("Uploading {count} dropped item(s)...")
        });
        if !self.show_files_panel {
            self.show_files_panel = true;
            self.handle.list_files(self.remote_dir.clone());
        }
        cx.notify();
    }

    fn pick_local_download_dir(&mut self, cx: &mut Context<Self>) {
        let tr = Tr(self.language);
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr.pick("选择本地下载保存目录", "Choose local download folder").into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(dir) = paths.into_iter().next() {
                    let _ = weak.update(cx, |this, cx| {
                        this.local_download_dir = dir;
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn begin_rename_entry(
        &mut self,
        path: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_delete_path = None;
        self.renaming_path = Some(path);
        self.rename_input.update(cx, |state, cx| {
            state.set_value(current_name, window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn commit_rename_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old_path) = self.renaming_path.take() else {
            return;
        };
        let new_name = self.rename_input.read(cx).value().trim().to_string();
        if !new_name.is_empty() && !new_name.contains(['/', '\\']) {
            let new_path = join_remote_path(&self.remote_dir, &new_name);
            if new_path != old_path {
                self.handle.rename_remote(old_path, new_path);
            }
        }
        self.rename_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        cx.notify();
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
        self.terminal.close(&self.handle);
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

        let local_dl_name = self
            .local_download_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.local_download_dir.to_string_lossy().to_string());
        let dl_dir_for_rows = self.local_download_dir.clone();
        let conflict_for_rows = self.file_conflict;

        div()
            .id("remote-files-drawer")
            .flex()
            .flex_col()
            .w(px(380.0))
            .h_full()
            .bg(p.bg)
            .border_l_1()
            .border_color(p.border)
            .p_3()
            .gap_2()
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.upload_dropped_paths(paths.paths(), cx);
            }))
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
                                Button::new("btn-file-conflict")
                                    .outline()
                                    .xsmall()
                                    .label(self.file_conflict_label())
                                    .tooltip(tr.pick(
                                        "切换同名文件冲突策略（重命名 / 覆盖 / 跳过）",
                                        "Toggle file conflict policy (Rename / Overwrite / Skip)",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_file_conflict(cx);
                                    })),
                            )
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
                                Button::new("btn-files-close")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(IconName::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_files_panel = false;
                                        this.pending_delete_path = None;
                                        this.renaming_path = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                // Compact action row: Upload Files + Upload Folder + Save-To dir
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
                            .gap_1()
                            .child(
                                Button::new("btn-files-upload")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Upload)
                                    .label(tr.upload_files())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_and_upload_paths(false, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-folder-upload")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::FolderUp)
                                    .label(tr.upload_folder())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_and_upload_paths(true, cx);
                                    })),
                            ),
                    )
                    .child(
                        Button::new("btn-pick-dl-dir")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Download)
                            .label(local_dl_name)
                            .tooltip(format!(
                                "{}: {}",
                                tr.pick("本地下载目录", "Local download folder"),
                                self.local_download_dir.display()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_local_download_dir(cx);
                            })),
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
            .children(self.renaming_path.is_some().then(|| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .p_1p5()
                    .rounded_md()
                    .bg(p.secondary)
                    .border_1()
                    .border_color(p.primary)
                    .child(div().flex_1().child(Input::new(&self.rename_input)))
                    .child(
                        Button::new("btn-rename-ok")
                            .primary()
                            .xsmall()
                            .compact()
                            .icon(IconName::Check)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_rename_entry(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-rename-cancel")
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.renaming_path = None;
                                cx.notify();
                            })),
                    )
            }))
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
                                let path_rename = entry.path.clone();
                                let name_rename = entry.name.clone();
                                let path_del = entry.path.clone();
                                let path_confirm = entry.path.clone();
                                let dl_dir = dl_dir_for_rows.clone();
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
                                            .child(
                                                Button::new(("file-dl", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(IconName::Download)
                                                    .tooltip(if is_dir {
                                                        tr.pick(
                                                            "递归下载整个文件夹",
                                                            "Download entire folder",
                                                        )
                                                    } else {
                                                        tr.download_tip()
                                                    })
                                                    .on_click(move |_, _, _| {
                                                        h_dl.download_path(
                                                            path_dl.clone(),
                                                            dl_dir.clone(),
                                                            conflict_for_rows,
                                                        );
                                                    }),
                                            )
                                            .child(
                                                Button::new(("file-rename", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(IconName::Pencil)
                                                    .tooltip(tr.rename_tip())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.begin_rename_entry(
                                                                path_rename.clone(),
                                                                name_rename.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_composing = !self.ime_preedit.is_empty();
        self.ime_preedit.clear();
        if !text.is_empty() && (was_composing || !text.is_ascii() || text.chars().count() > 1) {
            if self.terminal.open && self.terminal.focus_handle.is_focused(window) {
                self.handle
                    .terminal_input(self.terminal.id, text.as_bytes().to_vec());
            } else {
                self.handle.send_control(ControlMsg::TextInput {
                    text: text.to_string(),
                });
            }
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
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let ox: f32 = element_bounds.origin.x.into();
        let oy: f32 = element_bounds.origin.y.into();
        let w: f32 = element_bounds.size.width.into();
        let h: f32 = element_bounds.size.height.into();
        if self.terminal.open && self.terminal.focus_handle.is_focused(window) {
            let (cur_row, cur_col) = self.terminal.cursor_position();
            let cw = self.terminal_char_width.get().max(4.5);
            let x = (ox + (cur_col as f32) * cw).clamp(ox + 4.0, (ox + w - 16.0).max(ox + 4.0));
            let y = (oy + (cur_row as f32) * TERM_LINE_HEIGHT_PX)
                .clamp(oy + 4.0, (oy + h - TERM_LINE_HEIGHT_PX).max(oy + 4.0));
            return Some(Bounds {
                origin: point(px(x), px(y)),
                size: size(px(cw), px(TERM_LINE_HEIGHT_PX)),
            });
        }
        let pos = self.last_mouse_window_pos.get();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();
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
        let tunnels_label = if !self.tunnels.is_empty() {
            format!("{} ({})", tr.viewer_tunnels(), self.tunnels.len())
        } else {
            tr.viewer_tunnels().to_string()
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
                                        if this.show_conn_info {
                                            this.show_resolution_menu = false;
                                            this.show_tunnels_panel = false;
                                        }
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
                                {
                                    let res_label =
                                        format!("{}×{}", self.frame_dims.0, self.frame_dims.1);
                                    let btn = Button::new("btn-resolution")
                                        .small()
                                        .icon(IconName::Monitor)
                                        .label(res_label)
                                        .tooltip(tr.resolution_tip());
                                    if self.show_resolution_menu {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_resolution_menu(cx);
                                })),
                            )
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
                                    let btn = Button::new("btn-terminal")
                                        .small()
                                        .icon(IconName::Terminal)
                                        .label(tr.viewer_terminal());
                                    if self.terminal.open {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    }
                                }
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_terminal(window, cx);
                                })),
                            )
                            .child(
                                {
                                    let btn = Button::new("btn-tunnels")
                                        .small()
                                        .icon(IconName::ArrowLeftRight)
                                        .label(tunnels_label);
                                    if self.show_tunnels_panel || !self.tunnels.is_empty() {
                                        btn.primary()
                                    } else {
                                        btn.ghost()
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_tunnels_panel(cx);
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
                                        this.show_resolution_menu = false;
                                        this.show_tunnels_panel = false;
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
                // Main body: Interactive remote desktop canvas (+ optional Terminal split) + optional Files drawer
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .size_full()
                            .overflow_hidden()
                            .children((!(self.terminal.open && self.terminal.full_mode)).then(|| {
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
                        .on_drop::<ExternalPaths>(cx.listener(
                            |this, paths: &ExternalPaths, _, cx| {
                                this.upload_dropped_paths(paths.paths(), cx);
                            },
                        ))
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
                        }))
                    }))
                    .children(
                        self.terminal
                            .open
                            .then(|| self.render_terminal_panel(p, window, cx)),
                    )
                    // Connection details popover (available in both Desktop & Terminal modes)
                    .children(
                        (!self.toolbar_collapsed && self.show_conn_info)
                            .then(|| self.render_conn_info_popover(p, cx)),
                    )
                    // Remote resolution picker popover
                    .children(
                        (!self.toolbar_collapsed && self.show_resolution_menu)
                            .then(|| self.render_resolution_popover(p, window, cx)),
                    )
                    // TCP tunnel popover
                    .children(
                        (!self.toolbar_collapsed && self.show_tunnels_panel)
                            .then(|| self.render_tunnels_popover(p, cx)),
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
        choose_best_resolution, fit_aspect_bounds, format_bytes, join_remote_path,
        original_scale_bounds, point_to_norm,
    };
    use gpui_kit::{Bounds, point, px, size};
    use relaydesk_proto::DisplayResolution;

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

        let orig = original_scale_bounds(container, 1920, 1080, 1.0);
        let ow: f32 = orig.size.width.into();
        let oh: f32 = orig.size.height.into();
        assert!((ow - 1920.0).abs() < 0.1);
        assert!((oh - 1080.0).abs() < 0.1);

        // At 150% DPI scaling, 1:1 physical pixels map to 1280x720 logical pixels.
        let orig_hidpi = original_scale_bounds(container, 1920, 1080, 1.5);
        let hw: f32 = orig_hidpi.size.width.into();
        let hh: f32 = orig_hidpi.size.height.into();
        assert!((hw - 1280.0).abs() < 0.1);
        assert!((hh - 720.0).abs() < 0.1);
    }

    #[test]
    fn choose_best_resolution_prefers_exact_and_matching_aspect() {
        let modes = vec![
            DisplayResolution { width: 2560, height: 1440 },
            DisplayResolution { width: 1920, height: 1080 },
            DisplayResolution { width: 1600, height: 1200 },
            DisplayResolution { width: 1280, height: 720 },
            DisplayResolution { width: 1024, height: 768 },
        ];
        // Exact 2K match
        assert_eq!(
            choose_best_resolution(&modes, 2560, 1440),
            Some(DisplayResolution { width: 2560, height: 1440 })
        );
        // Without 2K, 16:9 1080p beats 4:3 1600x1200 on a 2K 16:9 monitor
        let no_2k = &modes[1..];
        assert_eq!(
            choose_best_resolution(no_2k, 2560, 1440),
            Some(DisplayResolution { width: 1920, height: 1080 })
        );
        // On a 1080p monitor, does not overshoot to 2K
        assert_eq!(
            choose_best_resolution(&modes, 1920, 1080),
            Some(DisplayResolution { width: 1920, height: 1080 })
        );
    }
}
