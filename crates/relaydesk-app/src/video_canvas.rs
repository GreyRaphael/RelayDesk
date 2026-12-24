use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        label::Label,
        ActiveTheme,
    },
    *,
};
use image::{Frame as ImgFrame, RgbaImage};
use relaydesk_core::{
    codec::BgraFrame,
    transport::TransportKind,
    viewer::{ViewerEvent, ViewerHandle},
};
use relaydesk_proto::{ControlMsg, MouseButton as ProtoMouseButton, UnifiedKeyCode};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::mpsc;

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

/// Custom GPUI Element painting a decoded BGRA `RenderImage` directly with aspect-ratio fitting.
struct VideoSurfaceElement {
    image: Option<Arc<RenderImage>>,
    frame_dims: (u32, u32),
    fitted_bounds_out: Rc<Cell<Bounds<Pixels>>>,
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
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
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
        let fitted = fit_aspect_bounds(bounds, self.frame_dims.0, self.frame_dims.1);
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
        _cx: &mut App,
    ) {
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

fn map_mouse_button(btn: MouseButton) -> Option<ProtoMouseButton> {
    match btn {
        MouseButton::Left => Some(ProtoMouseButton::Left),
        MouseButton::Right => Some(ProtoMouseButton::Right),
        MouseButton::Middle => Some(ProtoMouseButton::Middle),
        MouseButton::Navigate(NavigationDirection::Back) => Some(ProtoMouseButton::Back),
        MouseButton::Navigate(NavigationDirection::Forward) => Some(ProtoMouseButton::Forward),
    }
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
    hostname: String,
    os: String,
    decoder_backend: &'static str,
    transport: Option<TransportKind>,
    fps: f32,
    rtt_ms: u64,
    kbps: u32,
    status_text: String,
    on_close: Rc<dyn Fn(&mut Window, &mut App)>,
    _pump_task: Task<()>,
}

impl RemoteViewerView {
    pub fn new(
        handle: ViewerHandle,
        mut event_rx: mpsc::Receiver<ViewerEvent>,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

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
                                view.status_text = format!("Connected ({})", transport.label());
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
                            ViewerEvent::Stats { fps, rtt_ms, kbps } => {
                                view.fps = fps;
                                view.rtt_ms = rtt_ms;
                                view.kbps = kbps;
                                tracing::debug!(fps, rtt_ms, kbps, "RemoteViewerView stats");
                            }
                            ViewerEvent::Clipboard(_)
                            | ViewerEvent::Displays { .. }
                            | ViewerEvent::CursorShape { .. }
                            | ViewerEvent::CursorPos { .. }
                            | ViewerEvent::FileList { .. }
                            | ViewerEvent::TransferProgress { .. }
                            | ViewerEvent::TransferFinished { .. }
                            | ViewerEvent::Notice(_) => {}
                            ViewerEvent::Disconnected(reason) => {
                                view.status_text = format!("Disconnected: {reason}");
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
            hostname: "Connecting...".to_string(),
            os: String::new(),
            decoder_backend: "H.264",
            transport: None,
            fps: 0.0,
            rtt_ms: 0,
            kbps: 0,
            status_text: "Connecting...".to_string(),
            on_close: Rc::new(on_close),
            _pump_task: pump_task,
        }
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

    pub fn cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_modifiers(Modifiers::default());
        self.handle.disconnect();
        if let Some(old) = self.current_frame.take() {
            cx.drop_image(old, Some(window));
        }
        if let Some(old) = self.stale_frame.take() {
            cx.drop_image(old, Some(window));
        }
    }
}

impl Render for RemoteViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let handle_move = self.handle.clone();
        let handle_down = self.handle.clone();
        let handle_up = self.handle.clone();
        let handle_wheel = self.handle.clone();
        let handle_kdown = self.handle.clone();
        let handle_kup = self.handle.clone();
        let handle_idr = self.handle.clone();
        let handle_cad = self.handle.clone();
        let fitted_move = Rc::clone(&self.fitted_bounds);
        let fitted_down = Rc::clone(&self.fitted_bounds);
        let focus_click = self.focus_handle.clone();
        let on_close = Rc::clone(&self.on_close);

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

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .child(
                // Compact floating-style top toolbar
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .bg(theme.secondary)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Label::new(stats).text_sm())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(Label::new(self.status_text.clone()).text_xs())
                            .child(
                                Button::new("btn-cad")
                                    .label("Ctrl+Alt+Del")
                                    .on_click(move |_, _, _| {
                                        handle_cad.send_control(ControlMsg::SendCtrlAltDel);
                                    }),
                            )
                            .child(
                                Button::new("btn-idr")
                                    .label("Refresh Keyframe")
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
            .child(
                // Interactive remote desktop canvas
                div()
                    .id("remote-video-canvas")
                    .flex_1()
                    .size_full()
                    .track_focus(&self.focus_handle)
                    .on_mouse_move(move |ev: &MouseMoveEvent, _, _| {
                        if let Some((x_norm, y_norm)) = point_to_norm(ev.position, fitted_move.get())
                        {
                            handle_move.send_control(ControlMsg::MouseMove { x_norm, y_norm });
                        }
                    })
                    .on_mouse_down(MouseButton::Left, {
                        let h = handle_down.clone();
                        let fb = Rc::clone(&fitted_down);
                        let fc = focus_click.clone();
                        move |ev: &MouseDownEvent, window, cx| {
                            fc.focus(window, cx);
                            if let Some((x_norm, y_norm)) = point_to_norm(ev.position, fb.get()) {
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
                            if let Some((x_norm, y_norm)) = point_to_norm(ev.position, fb.get()) {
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
                    .on_key_down(move |ev: &KeyDownEvent, _, _| {
                        if let Some(code) = UnifiedKeyCode::from_gpui_key(&ev.keystroke.key) {
                            handle_kdown.send_control(ControlMsg::KeyEvent { code, down: true });
                        } else if let Some(ch) = &ev.keystroke.key_char {
                            if !ch.is_empty() {
                                handle_kdown.send_control(ControlMsg::TextInput {
                                    text: ch.clone(),
                                });
                            }
                        }
                    })
                    .on_key_up(move |ev: &KeyUpEvent, _, _| {
                        if let Some(code) = UnifiedKeyCode::from_gpui_key(&ev.keystroke.key) {
                            handle_kup.send_control(ControlMsg::KeyEvent { code, down: false });
                        }
                    })
                    .child(VideoSurfaceElement {
                        image: self.current_frame.clone(),
                        frame_dims: self.frame_dims,
                        fitted_bounds_out: Rc::clone(&self.fitted_bounds),
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{fit_aspect_bounds, point_to_norm};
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
    }
}
