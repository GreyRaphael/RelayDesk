use crate::key_grab::{SystemKeyGrabber, send_shortcut, supports_os_key_grab};
use gpui_kit::{
    base::StyledExt,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        label::Label,
        ActiveTheme,
    },
    *,
};
use image::{Frame as ImgFrame, RgbaImage};
use relaydesk_core::{
    codec::BgraFrame,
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
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::Original => "1:1",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Fit => Self::Original,
            Self::Original => Self::Fit,
        }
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
    new_folder_input: Entity<InputState>,
    transfers: Vec<TransferRow>,

    // View & quality state
    scale_mode: ScaleMode,
    quality_preset: QualityPreset,
    reconnecting: Option<(u32, u64, String)>,

    // Session info
    hostname: String,
    os: String,
    decoder_backend: &'static str,
    transport: Option<TransportKind>,
    fps: f32,
    rtt_ms: u64,
    kbps: u32,
    status_text: String,
    on_title_changed: Rc<dyn Fn(String, &mut App)>,
    on_close: Rc<dyn Fn(&mut Window, &mut App)>,
    _pump_task: Task<()>,
}

impl RemoteViewerView {
    pub fn new(
        handle: ViewerHandle,
        mut event_rx: mpsc::Receiver<ViewerEvent>,
        on_title_changed: impl Fn(String, &mut App) + 'static,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
            InputState::new(window, cx).placeholder("New folder name")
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
                                view.status_text = format!("Connected ({})", transport.label());
                                let title = format!("{} ({})", view.hostname, transport.label());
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
                                view.status_text = if ok {
                                    format!("{name}: {detail}")
                                } else {
                                    format!("Transfer failed ({name}): {detail}")
                                };
                                if ok && is_upload && view.show_files_panel {
                                    view.handle.list_files(view.remote_dir.clone());
                                }
                            }
                            ViewerEvent::Notice(msg) => {
                                view.status_text = msg;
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
                                view.reconnecting = Some((attempt, delay_secs, reason.clone()));
                                view.status_text = format!(
                                    "Reconnecting (#{attempt} in {delay_secs}s): {reason}"
                                );
                                let title = format!("{} (Reconnecting...)", view.hostname);
                                let cb = Rc::clone(&view.on_title_changed);
                                cb(title, cx);
                            }
                            ViewerEvent::Disconnected(reason) => {
                                view.reconnecting = None;
                                view.status_text = format!("Disconnected: {reason}");
                                let title = format!("{} (Offline)", view.hostname);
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
            new_folder_input,
            transfers: Vec::new(),
            scale_mode: ScaleMode::Fit,
            quality_preset: QualityPreset::AutoAbr,
            reconnecting: None,
            hostname: "Connecting...".to_string(),
            os: String::new(),
            decoder_backend: "H.264",
            transport: None,
            fps: 0.0,
            rtt_ms: 0,
            kbps: 0,
            status_text: "Connecting...".to_string(),
            on_title_changed: Rc::new(on_title_changed),
            on_close: Rc::new(on_close),
            _pump_task: pump_task,
        }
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
        self.status_text = self.quality_preset.label().to_string();
        cx.notify();
    }

    fn toggle_scale_mode(&mut self, cx: &mut Context<Self>) {
        self.scale_mode = self.scale_mode.toggle();
        self.status_text = format!("View scale: {}", self.scale_mode.label());
        cx.notify();
    }

    fn toggle_key_grab(&mut self, cx: &mut Context<Self>) {
        self.grab_system_keys = !self.grab_system_keys;
        self.sync_key_grab();
        self.status_text = if self.grab_system_keys {
            "System key grab ON (Win / Alt+Tab forwarded to remote)".to_string()
        } else {
            "System key grab OFF".to_string()
        };
        cx.notify();
    }

    fn render_shortcuts_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let shortcuts: &[(&str, &[UnifiedKeyCode])] = &[
            ("Win", &[UnifiedKeyCode::MetaLeft]),
            ("Alt+Tab", &[UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]),
            ("Win+D", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD]),
            ("Win+E", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyE]),
            ("Win+R", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyR]),
            ("Win+L", &[UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyL]),
            (
                "TaskMgr",
                &[
                    UnifiedKeyCode::ControlLeft,
                    UnifiedKeyCode::ShiftLeft,
                    UnifiedKeyCode::Escape,
                ],
            ),
            ("PrtSc", &[UnifiedKeyCode::PrintScreen]),
        ];

        let handle_cad = self.handle.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_3()
            .py_1()
            .gap_2()
            .bg(theme.background)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(Label::new("Send Shortcut:").text_xs())
                    .children(shortcuts.iter().enumerate().map(|(idx, (label, keys))| {
                        let h = self.handle.clone();
                        let seq: Vec<UnifiedKeyCode> = keys.to_vec();
                        Button::new(("sc-btn", idx))
                            .label(*label)
                            .on_click(move |_, _, _| {
                                send_shortcut(&h, &seq);
                            })
                    }))
                    .child(
                        Button::new("sc-cad")
                            .label("Ctrl+Alt+Del")
                            .on_click(move |_, _, _| {
                                handle_cad.send_control(ControlMsg::SendCtrlAltDel);
                            }),
                    ),
            )
            .children(supports_os_key_grab().then(|| {
                let btn = Button::new("btn-grab-keys").label(if self.grab_system_keys {
                    "Grab Win/Alt+Tab: ON"
                } else {
                    "Grab Win/Alt+Tab: OFF"
                });
                let btn = if self.grab_system_keys {
                    btn.primary()
                } else {
                    btn
                };
                btn.on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_key_grab(cx);
                }))
            }))
    }

    fn sync_modifiers(&mut self, next: Modifiers) {
        let pairs = [
            (self.last_modifiers.control, next.control, UnifiedKeyCode::ControlLeft),
            (self.last_modifiers.shift, next.shift, UnifiedKeyCode::ShiftLeft),
            (self.last_modifiers.alt, next.alt, UnifiedKeyCode::AltLeft),
            (self.last_modifiers.platform, next.platform, UnifiedKeyCode::MetaLeft),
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
        if self.show_files_panel {
            self.handle.list_files(self.remote_dir.clone());
        }
        cx.notify();
    }

    fn pick_and_upload_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Upload files to remote machine".into()),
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
                        this.status_text = format!("Uploading {count} file(s)...");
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

    fn render_files_drawer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let handle_up = self.handle.clone();
        let handle_ref = self.handle.clone();
        let parent_opt = self.remote_parent.clone();
        let cur_dir = self.remote_dir.clone();
        let cur_dir_label = if self.remote_dir.is_empty() {
            "Loading...".to_string()
        } else {
            self.remote_dir.clone()
        };

        div()
            .flex()
            .flex_col()
            .w(px(360.0))
            .h_full()
            .bg(theme.background)
            .border_l_1()
            .border_color(theme.border)
            .p_3()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(Label::new("Remote Files").font_semibold())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .child(
                                Button::new("btn-files-up")
                                    .label("Up")
                                    .on_click(move |_, _, _| {
                                        if let Some(parent) = &parent_opt {
                                            handle_up.list_files(parent.clone());
                                        }
                                    }),
                            )
                            .child(
                                Button::new("btn-files-refresh")
                                    .label("Refresh")
                                    .on_click(move |_, _, _| {
                                        handle_ref.list_files(cur_dir.clone());
                                    }),
                            )
                            .child(
                                Button::new("btn-files-upload")
                                    .primary()
                                    .label("Upload")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_and_upload_files(cx);
                                    })),
                            ),
                    ),
            )
            .child(Label::new(cur_dir_label).text_xs())
            .children(self.files_error.clone().map(|err| {
                Label::new(format!("Error: {err}")).text_xs()
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.new_folder_input)))
                    .child(
                        Button::new("btn-mkdir")
                            .label("+ Dir")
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
                    .children(self.remote_entries.iter().enumerate().map(|(idx, entry)| {
                        let path_open = entry.path.clone();
                        let path_dl = entry.path.clone();
                        let path_del = entry.path.clone();
                        let h_open = self.handle.clone();
                        let h_dl = self.handle.clone();
                        let h_del = self.handle.clone();
                        let label = if entry.is_dir {
                            format!("[DIR] {}", entry.name)
                        } else {
                            format!("{}  ({})", entry.name, format_bytes(entry.size))
                        };

                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.border)
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .child(Label::new(label).text_xs()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_1()
                                    .children(if entry.is_dir {
                                        vec![
                                            Button::new(("dir-open", idx))
                                                .label("Open")
                                                .on_click(move |_, _, _| {
                                                    h_open.list_files(path_open.clone());
                                                })
                                                .into_any_element(),
                                        ]
                                    } else {
                                        vec![
                                            Button::new(("file-dl", idx))
                                                .primary()
                                                .label("DL")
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
                                            .danger()
                                            .label("Del")
                                            .on_click(move |_, _, _| {
                                                h_del.delete_remote(path_del.clone());
                                            }),
                                    ),
                            )
                    })),
            )
            .children((!self.transfers.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(Label::new("Transfers").text_xs().font_semibold())
                    .children(self.transfers.iter().enumerate().map(|(idx, tr)| {
                        let arrow = if tr.is_upload { "↑" } else { "↓" };
                        let pct = if tr.total_bytes > 0 {
                            ((tr.done_bytes as f64 / tr.total_bytes as f64) * 100.0).round() as u32
                        } else if tr.finished && tr.ok {
                            100
                        } else {
                            0
                        };
                        let summary = if tr.finished {
                            if tr.ok {
                                format!("{arrow} {} (Done)", tr.name)
                            } else {
                                format!("{arrow} {} (Err: {})", tr.name, tr.detail)
                            }
                        } else {
                            format!(
                                "{arrow} {}  {}% ({}/{})",
                                tr.name,
                                pct,
                                format_bytes(tr.done_bytes),
                                format_bytes(tr.total_bytes)
                            )
                        };
                        let cancel_id = tr.id;
                        let h_cancel = self.handle.clone();
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(div().flex_1().child(Label::new(summary).text_xs()))
                            .children((!tr.finished).then(|| {
                                Button::new(("tr-cancel", idx))
                                    .danger()
                                    .label("×")
                                    .on_click(move |_, _, _| {
                                        h_cancel.cancel_transfer(cancel_id);
                                    })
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
        // Forward IME commits (Chinese/CJK/Unicode, multi-character commits, or post-composition
        // words) via `ControlMsg::TextInput`. Single ASCII keystrokes without active composition
        // are already delivered as hardware `UnifiedKeyCode` down/up pairs in `on_key_down`.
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
        // Position the OS Chinese IME candidate window near the active cursor inside the canvas.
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
        let bg_color = cx.theme().background;
        let secondary_color = cx.theme().secondary;
        let border_color = cx.theme().border;
        let handle_move = self.handle.clone();
        let handle_down = self.handle.clone();
        let handle_up = self.handle.clone();
        let handle_wheel = self.handle.clone();
        let handle_idr = self.handle.clone();
        let handle_cad = self.handle.clone();
        let handle_reconn = self.handle.clone();
        let on_close_banner = Rc::clone(&self.on_close);
        let fitted_move = Rc::clone(&self.fitted_bounds);
        let fitted_down = Rc::clone(&self.fitted_bounds);
        let mouse_pos_move = Rc::clone(&self.last_mouse_window_pos);
        let mouse_pos_down = Rc::clone(&self.last_mouse_window_pos);
        let focus_click = self.focus_handle.clone();
        let on_close = Rc::clone(&self.on_close);
        let self_entity = cx.entity();

        let transport_label = self
            .transport
            .map(|t| t.label())
            .unwrap_or("Connecting");
        let stats = format!(
            "{} ({})  |  {}  |  {}  |  {}x{}  |  {:.0} fps  |  {} ms  |  {} kbps",
            self.hostname,
            self.os,
            transport_label,
            self.decoder_backend,
            self.frame_dims.0,
            self.frame_dims.1,
            self.fps,
            self.rtt_ms,
            self.kbps
        );

        let cursor_overlay = self.cursor_visible.then(|| {
            self.cursor_image.as_ref().map(|img| CursorOverlay {
                image: Arc::clone(img),
                width: self.cursor_size.0,
                height: self.cursor_size.1,
                hotspot_x: self.cursor_hotspot.0,
                hotspot_y: self.cursor_hotspot.1,
                x_norm: self.cursor_pos.0,
                y_norm: self.cursor_pos.1,
            })
        }).flatten();

        let display_buttons: Vec<AnyElement> = if self.displays.len() > 1 {
            self.displays
                .iter()
                .map(|d| {
                    let idx = d.index;
                    let is_active = idx == self.active_display;
                    let h = self.handle.clone();
                    let label = format!("M{}", idx + 1);
                    let btn = Button::new(("disp-btn", idx as usize)).label(label);
                    let btn = if is_active { btn.primary() } else { btn };
                    btn.on_click(move |_, _, _| {
                        h.select_display(idx);
                    })
                    .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(bg_color)
            .child(
                // Compact floating-style top toolbar
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .bg(secondary_color)
                    .border_b_1()
                    .border_color(border_color)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(Label::new(stats).text_sm())
                            .children(display_buttons),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(Label::new(self.status_text.clone()).text_xs())
                            .child(
                                Button::new("btn-quality")
                                    .label(self.quality_preset.label())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_quality(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-scale")
                                    .label(self.scale_mode.label())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_scale_mode(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-fullscreen")
                                    .label(if is_fullscreen { "Exit Full" } else { "Full" })
                                    .on_click(|_, window, _| {
                                        window.toggle_fullscreen();
                                    }),
                            )
                            .child(
                                {
                                    let btn = Button::new("btn-keys").label("Keys");
                                    if self.show_shortcuts_bar || self.grab_system_keys {
                                        btn.primary()
                                    } else {
                                        btn
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_shortcuts_bar = !this.show_shortcuts_bar;
                                    cx.notify();
                                })),
                            )
                            .child(
                                {
                                    let btn = Button::new("btn-files").label("Files");
                                    if self.show_files_panel {
                                        btn.primary()
                                    } else {
                                        btn
                                    }
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_files_panel(cx);
                                })),
                            )
                            .child(
                                Button::new("btn-cad")
                                    .label("Ctrl+Alt+Del")
                                    .on_click(move |_, _, _| {
                                        handle_cad.send_control(ControlMsg::SendCtrlAltDel);
                                    }),
                            )
                            .child(
                                Button::new("btn-idr")
                                    .label("Keyframe")
                                    .on_click(move |_, _, _| {
                                        handle_idr.request_keyframe();
                                    }),
                            )
                            .child(
                                Button::new("btn-disconnect")
                                    .danger()
                                    .label("Disconnect")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.cleanup(window, cx);
                                        (on_close)(window, cx);
                                    })),
                            ),
                    ),
            )
            .children(self.show_shortcuts_bar.then(|| self.render_shortcuts_bar(cx)))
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
                                    ScrollDelta::Lines(p) => (p.x, p.y),
                                    ScrollDelta::Pixels(p) => {
                                        let x: f32 = p.x.into();
                                        let y: f32 = p.y.into();
                                        (x / 40.0, y / 40.0)
                                    }
                                };
                                handle_wheel.send_control(ControlMsg::MouseWheel { dx, dy });
                            })
                            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, _| {
                                this.sync_modifiers(ev.modifiers);
                            }))
                            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, _| {
                                // While OS IME is composing Chinese/CJK characters, let
                                // `EntityInputHandler` receive and commit the final string.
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
                            .children(self.reconnecting.as_ref().map(|(attempt, delay_secs, reason)| {
                                let h_now = handle_reconn.clone();
                                let on_cancel = Rc::clone(&on_close_banner);
                                div()
                                    .absolute()
                                    .top_4()
                                    .left_4()
                                    .px_4()
                                    .py_3()
                                    .rounded_md()
                                    .bg(secondary_color)
                                    .border_1()
                                    .border_color(border_color)
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        Label::new(format!(
                                            "Connection lost ({reason}) — reconnecting #{attempt} in {delay_secs}s..."
                                        ))
                                        .text_sm(),
                                    )
                                    .child(
                                        Button::new("btn-reconn-now")
                                            .primary()
                                            .label("Reconnect Now")
                                            .on_click(move |_, _, _| {
                                                h_now.reconnect_now();
                                            }),
                                    )
                                    .child(
                                        Button::new("btn-reconn-cancel")
                                            .danger()
                                            .label("Cancel")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.cleanup(window, cx);
                                                (on_cancel)(window, cx);
                                            })),
                                    )
                            }))
                            .children((!self.ime_preedit.is_empty()).then(|| {
                                div()
                                    .absolute()
                                    .bottom_3()
                                    .left_3()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(secondary_color)
                                    .border_1()
                                    .border_color(border_color)
                                    .child(Label::new(format!("IME: {}", self.ime_preedit)).text_sm())
                            })),
                    )
                    .children(self.show_files_panel.then(|| self.render_files_drawer(cx))),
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
        // 16:9 frame inside 2000x1000 ultrawide container -> height-limited (1777.78 x 1000)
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

        // Center of fitted rect maps to (0.5, 0.5)
        let (nx, ny) = point_to_norm(point(px(1000.0), px(540.0)), fitted).unwrap();
        assert!((nx - 0.5).abs() < 0.01);
        assert!((ny - 0.5).abs() < 0.01);

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(join_remote_path(r"C:\Users\gewei", "docs"), r"C:\Users\gewei\docs");
        assert_eq!(join_remote_path("/home/gewei/", "docs"), "/home/gewei/docs");

        // 1:1 original scale pins to origin when frame exceeds container, centers when smaller.
        let orig_big = original_scale_bounds(container, 3840, 2160);
        assert_eq!(f32::from(orig_big.size.width), 3840.0);
        assert_eq!(f32::from(orig_big.origin.x), 0.0);
        let orig_small = original_scale_bounds(container, 800, 600);
        assert!((f32::from(orig_small.origin.x) - 600.0).abs() < 0.1);
    }
}
