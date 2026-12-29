#![cfg(target_os = "linux")]

use crate::capture::ScreenCapturer;
use crate::codec::BgraFrame;
use crate::input::InputInjector;
use crate::platform::mouse_button_to_linux_evdev;
use anyhow::{Context, Result, anyhow};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use relaydesk_proto::{DisplayInfo, MouseButton, UnifiedKeyCode};
use std::os::fd::OwnedFd;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;
use tracing::{debug, info};

#[derive(Debug, Clone)]
struct WaylandStreamInfo {
    node_id: u32,
    display: DisplayInfo,
}

/// Shared handle keeping the combined Wayland `RemoteDesktop` + `ScreenCast` portal session alive
/// for both multi-monitor video capture and input injection.
struct PortalSessionGuard {
    remote_desktop: RemoteDesktop,
    session: Session<RemoteDesktop>,
    streams: Vec<WaylandStreamInfo>,
    active_index: AtomicUsize,
}

impl PortalSessionGuard {
    fn active_stream(&self) -> &WaylandStreamInfo {
        let idx = self
            .active_index
            .load(Ordering::Relaxed)
            .min(self.streams.len().saturating_sub(1));
        &self.streams[idx]
    }
}

/// Opens a combined Wayland XDG Desktop Portal session (`RemoteDesktop` + `ScreenCast`),
/// returning `(capturer, injector, optional_new_restore_token)`.
pub fn open_wayland_host_session(
    rt: tokio::runtime::Handle,
    saved_restore_token: Option<String>,
) -> Result<(WaylandCapturer, WaylandPortalInjector, Option<String>)> {
    let open_fut = async {
        let remote_desktop = RemoteDesktop::new()
            .await
            .context("org.freedesktop.portal.RemoteDesktop unavailable (requires Wayland desktop portal)")?;
        let screencast = Screencast::new()
            .await
            .context("org.freedesktop.portal.ScreenCast unavailable")?;

        let session = remote_desktop
            .create_session(Default::default())
            .await
            .context("RemoteDesktop::create_session failed")?;

        let mut dev_opts = SelectDevicesOptions::default()
            .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        if let Some(tok) = saved_restore_token.as_deref().filter(|s| !s.is_empty()) {
            dev_opts = dev_opts.set_restore_token(tok);
        }
        remote_desktop
            .select_devices(&session, dev_opts)
            .await
            .context("RemoteDesktop::select_devices failed")?;

        let src_opts = SelectSourcesOptions::default()
            .set_sources(SourceType::MONITOR)
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_multiple(true)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        screencast
            .select_sources(&session, src_opts)
            .await
            .context("Screencast::select_sources failed")?;

        let started = remote_desktop
            .start(&session, None, Default::default())
            .await
            .context("RemoteDesktop::start failed")?
            .response()
            .context("Wayland portal permission denied or canceled")?;

        let new_token = started.restore_token().map(str::to_owned);
        let streams: Vec<WaylandStreamInfo> = started
            .streams()
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let (w, h) = s
                    .size()
                    .map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
                    .unwrap_or((1920, 1080));
                let (x, y) = s.position().unwrap_or((0, 0));
                WaylandStreamInfo {
                    node_id: s.pipe_wire_node_id(),
                    display: DisplayInfo {
                        index: idx as u32,
                        name: if idx == 0 {
                            "Display 1 (Primary)".to_string()
                        } else {
                            format!("Display {}", idx + 1)
                        },
                        width: w,
                        height: h,
                        x,
                        y,
                        primary: idx == 0,
                    },
                }
            })
            .collect();
        if streams.is_empty() {
            return Err(anyhow!("Wayland portal returned no screencast streams"));
        }

        let pw_fd = screencast
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .context("Screencast::open_pipe_wire_remote failed")?;

        info!(
            stream_count = streams.len(),
            first_node_id = streams[0].node_id,
            width = streams[0].display.width,
            height = streams[0].display.height,
            has_restore_token = new_token.is_some(),
            "Wayland RemoteDesktop + ScreenCast portal session established"
        );

        let guard = Arc::new(PortalSessionGuard {
            remote_desktop,
            session,
            streams,
            active_index: AtomicUsize::new(0),
        });

        Ok::<_, anyhow::Error>((guard, pw_fd, new_token))
    };

    // Guard against nested `block_on` if a caller ever invokes this from an async worker thread.
    let (guard, pw_fd, new_token) = if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(|| rt.block_on(open_fut))?
    } else {
        rt.block_on(open_fut)?
    };

    let capturer = WaylandCapturer::start(Arc::clone(&guard), pw_fd)?;
    let injector = WaylandPortalInjector::spawn(rt, guard);
    Ok((capturer, injector, new_token))
}

enum WaylandInputCmd {
    MouseMove { x_norm: f32, y_norm: f32 },
    MouseButton { button: MouseButton, down: bool },
    MouseWheel { dx: f32, dy: f32 },
    KeyEvent { code: UnifiedKeyCode, down: bool },
    TextInput(String),
}

/// Wayland input injector dispatching portal D-Bus calls on a dedicated ordered async task
/// so calling `InputInjector` from inside `host.rs`'s Tokio control loop never panics with
/// nested `block_on` and never stalls ping/clipboard/file-transfer traffic.
pub struct WaylandPortalInjector {
    tx: mpsc::Sender<WaylandInputCmd>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl WaylandPortalInjector {
    fn spawn(rt: tokio::runtime::Handle, guard: Arc<PortalSessionGuard>) -> Self {
        let (tx, mut rx) = mpsc::channel::<WaylandInputCmd>(256);
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let err_slot = Arc::clone(&last_error);
        let record_err = move |op: &str, e: &dyn std::fmt::Display| {
            debug!(op, error = %e, "Wayland portal input error");
            if let Ok(mut g) = err_slot.lock() {
                *g = Some(format!(
                    "Linux Wayland 被控端拒绝了键鼠输入（可能处于锁屏界面或远程桌面授权已失效：{e}）"
                ));
            }
        };
        rt.spawn(async move {
            let mut wheel_accum = crate::platform::DiscreteWheelAccumulator::default();
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    WaylandInputCmd::MouseMove { x_norm, y_norm } => {
                        let active = guard.active_stream();
                        let x = (x_norm.clamp(0.0, 1.0) as f64) * (active.display.width as f64);
                        let y = (y_norm.clamp(0.0, 1.0) as f64) * (active.display.height as f64);
                        if let Err(e) = guard
                            .remote_desktop
                            .notify_pointer_motion_absolute(
                                &guard.session,
                                active.node_id,
                                x,
                                y,
                                Default::default(),
                            )
                            .await
                        {
                            record_err("pointer_motion", &e);
                        }
                    }
                    WaylandInputCmd::MouseButton { button, down } => {
                        let code = mouse_button_to_linux_evdev(button);
                        let state = if down {
                            KeyState::Pressed
                        } else {
                            KeyState::Released
                        };
                        if let Err(e) = guard
                            .remote_desktop
                            .notify_pointer_button(
                                &guard.session,
                                code,
                                state,
                                Default::default(),
                            )
                            .await
                        {
                            record_err("pointer_button", &e);
                        }
                    }
                    WaylandInputCmd::MouseWheel { dx, dy } => {
                        let (sx, sy) = wheel_accum.push(dx, dy);
                        if sy != 0 {
                            // Wayland discrete axis: positive steps = scroll down, opposite of +dy=up.
                            let steps = (-sy).clamp(-10, 10);
                            if let Err(e) = guard
                                .remote_desktop
                                .notify_pointer_axis_discrete(
                                    &guard.session,
                                    Axis::Vertical,
                                    steps,
                                    Default::default(),
                                )
                                .await
                            {
                                record_err("pointer_wheel_v", &e);
                            }
                        }
                        if sx != 0 {
                            let steps = sx.clamp(-10, 10);
                            if let Err(e) = guard
                                .remote_desktop
                                .notify_pointer_axis_discrete(
                                    &guard.session,
                                    Axis::Horizontal,
                                    steps,
                                    Default::default(),
                                )
                                .await
                            {
                                record_err("pointer_wheel_h", &e);
                            }
                        }
                    }
                    WaylandInputCmd::KeyEvent { code, down } => {
                        let evdev = code.to_linux_evdev();
                        let state = if down {
                            KeyState::Pressed
                        } else {
                            KeyState::Released
                        };
                        if let Err(e) = guard
                            .remote_desktop
                            .notify_keyboard_keycode(
                                &guard.session,
                                evdev,
                                state,
                                Default::default(),
                            )
                            .await
                        {
                            record_err("keyboard", &e);
                        }
                    }
                    WaylandInputCmd::TextInput(text) => {
                        if text.is_empty() {
                            continue;
                        }
                        // Wayland RemoteDesktop portal only exposes evdev keycodes (no Unicode API).
                        // Inject committed IME/Unicode text cleanly via clipboard + Ctrl+V.
                        let ok = tokio::task::spawn_blocking(move || {
                            arboard::Clipboard::new()
                                .and_then(|mut cb| cb.set_text(text))
                                .is_ok()
                        })
                        .await
                        .unwrap_or(false);
                        if ok {
                            tokio::time::sleep(std::time::Duration::from_millis(12)).await;
                            let ctrl = UnifiedKeyCode::ControlLeft.to_linux_evdev();
                            let v = UnifiedKeyCode::KeyV.to_linux_evdev();
                            let _ = guard
                                .remote_desktop
                                .notify_keyboard_keycode(
                                    &guard.session,
                                    ctrl,
                                    KeyState::Pressed,
                                    Default::default(),
                                )
                                .await;
                            let _ = guard
                                .remote_desktop
                                .notify_keyboard_keycode(
                                    &guard.session,
                                    v,
                                    KeyState::Pressed,
                                    Default::default(),
                                )
                                .await;
                            let _ = guard
                                .remote_desktop
                                .notify_keyboard_keycode(
                                    &guard.session,
                                    v,
                                    KeyState::Released,
                                    Default::default(),
                                )
                                .await;
                            let _ = guard
                                .remote_desktop
                                .notify_keyboard_keycode(
                                    &guard.session,
                                    ctrl,
                                    KeyState::Released,
                                    Default::default(),
                                )
                                .await;
                        }
                    }
                }
            }
        });
        Self { tx, last_error }
    }

    fn take_pending_error(&self) -> Result<()> {
        if let Some(msg) = self.last_error.lock().ok().and_then(|mut g| g.take()) {
            anyhow::bail!("{msg}");
        }
        Ok(())
    }
}

impl InputInjector for WaylandPortalInjector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        let _ = self
            .tx
            .try_send(WaylandInputCmd::MouseMove { x_norm, y_norm });
        self.take_pending_error()
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let _ = self
            .tx
            .try_send(WaylandInputCmd::MouseButton { button, down });
        self.take_pending_error()
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        let _ = self.tx.try_send(WaylandInputCmd::MouseWheel { dx, dy });
        self.take_pending_error()
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        let _ = self.tx.try_send(WaylandInputCmd::KeyEvent { code, down });
        self.take_pending_error()
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        if !text.is_empty() {
            let _ = self
                .tx
                .try_send(WaylandInputCmd::TextInput(text.to_string()));
        }
        self.take_pending_error()
    }
}

#[cfg(feature = "wayland-pipewire")]
mod pw_capture {
    use super::*;
    use pipewire as pw;
    use pw::spa::{
        param::video::{VideoFormat, VideoInfoRaw},
        pod::Pod,
        utils::Direction,
    };
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use tracing::warn;

    struct Mailbox {
        latest: Mutex<Option<BgraFrame>>,
        recycled: Mutex<Option<Vec<u8>>>,
        notify: Condvar,
    }

    pub struct WaylandCapturer {
        guard: Arc<PortalSessionGuard>,
        pw_fd: OwnedFd,
        dims: (u32, u32),
        mailbox: Arc<Mailbox>,
        quit_tx: Option<pw::channel::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl WaylandCapturer {
        pub(super) fn start(guard: Arc<PortalSessionGuard>, pw_fd: OwnedFd) -> Result<Self> {
            let active = guard.active_stream();
            let dims = (active.display.width, active.display.height);
            let node_id = active.node_id;
            let mailbox = Arc::new(Mailbox {
                latest: Mutex::new(None),
                recycled: Mutex::new(None),
                notify: Condvar::new(),
            });
            let mut cap = Self {
                guard,
                pw_fd,
                dims,
                mailbox,
                quit_tx: None,
                thread: None,
            };
            cap.spawn_stream_thread(node_id)?;
            Ok(cap)
        }

        fn stop_stream_thread(&mut self) {
            if let Some(tx) = self.quit_tx.take() {
                let _ = tx.send(());
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }

        fn spawn_stream_thread(&mut self, node_id: u32) -> Result<()> {
            self.stop_stream_thread();
            if let Ok(mut slot) = self.mailbox.latest.lock() {
                *slot = None;
            }
            let fd_dup = self
                .pw_fd
                .try_clone()
                .context("failed to duplicate PipeWire remote fd")?;
            let (quit_tx, quit_rx) = pw::channel::channel::<()>();
            let mb = Arc::clone(&self.mailbox);

            let thread = std::thread::Builder::new()
                .name("relaydesk-pipewire".into())
                .spawn(move || {
                    if let Err(e) = run_pipewire_loop(fd_dup, node_id, mb, quit_rx) {
                        warn!(error = %e, "PipeWire capture loop exited");
                    }
                })
                .context("failed to spawn PipeWire capture thread")?;
            self.quit_tx = Some(quit_tx);
            self.thread = Some(thread);
            Ok(())
        }
    }

    impl Drop for WaylandCapturer {
        fn drop(&mut self) {
            self.stop_stream_thread();
        }
    }

    impl ScreenCapturer for WaylandCapturer {
        fn dimensions(&self) -> (u32, u32) {
            self.dims
        }

        fn displays(&self) -> Vec<DisplayInfo> {
            self.guard.streams.iter().map(|s| s.display.clone()).collect()
        }

        fn active_display_index(&self) -> u32 {
            self.guard.active_index.load(Ordering::Relaxed) as u32
        }

        fn select_display(&mut self, index: u32) -> Result<()> {
            let clamped = (index as usize).min(self.guard.streams.len().saturating_sub(1));
            let prev = self.guard.active_index.swap(clamped, Ordering::AcqRel);
            if prev != clamped || self.thread.is_none() {
                let stream = &self.guard.streams[clamped];
                self.dims = (stream.display.width, stream.display.height);
                self.spawn_stream_thread(stream.node_id)?;
            }
            Ok(())
        }

        fn recycle_frame(&mut self, frame: BgraFrame) {
            if let Ok(mut slot) = self.mailbox.recycled.lock() {
                *slot = Some(frame.data);
            }
        }

        fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
            let guard = self
                .mailbox
                .latest
                .lock()
                .map_err(|_| anyhow!("PipeWire mailbox lock poisoned"))?;
            let (mut guard, _) = self
                .mailbox
                .notify
                .wait_timeout_while(guard, Duration::from_millis(33), |slot| slot.is_none())
                .map_err(|_| anyhow!("PipeWire mailbox condvar poisoned"))?;
            if let Some(frame) = guard.take() {
                self.dims = (frame.width, frame.height);
                return Ok(Some(frame));
            }
            Ok(None)
        }
    }

    fn run_pipewire_loop(
        pw_fd: OwnedFd,
        node_id: u32,
        mailbox: Arc<Mailbox>,
        quit_rx: pw::channel::Receiver<()>,
    ) -> Result<()> {
        static PW_INIT: std::sync::Once = std::sync::Once::new();
        PW_INIT.call_once(|| {
            pw::init();
        });
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_fd_rc(pw_fd, None)?;

        let loop_weak = mainloop.downgrade();
        let _quit_attach = quit_rx.attach(mainloop.loop_(), move |_| {
            if let Some(ml) = loop_weak.upgrade() {
                ml.quit();
            }
        });

        let stream = pw::stream::StreamBox::new(
            &core,
            "relaydesk-capture",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )?;

        let format_state = Arc::new(Mutex::new(VideoInfoRaw::new()));
        let fmt_param = Arc::clone(&format_state);
        let fmt_proc = Arc::clone(&format_state);

        let _listener = stream
            .add_local_listener_with_user_data(())
            .param_changed(move |_, _, id, param| {
                let Some(param) = param else { return };
                if id != pw::spa::param::ParamType::Format.as_raw() {
                    return;
                }
                if let Ok(mut info) = fmt_param.lock() {
                    let _ = info.parse(param);
                }
            })
            .process(move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let chunk_offset = data.chunk().offset() as usize;
                let chunk_size = data.chunk().size() as usize;
                let chunk_stride_raw = data.chunk().stride();
                if chunk_stride_raw <= 0 {
                    return;
                }
                let chunk_stride = chunk_stride_raw as usize;
                let Some(full_raw) = data.data() else {
                    warn!("PipeWire frame has no CPU-mapped memory slice (DMA-BUF only?)");
                    return;
                };
                let Some(chunk_end) = chunk_offset.checked_add(chunk_size) else {
                    return;
                };
                if chunk_size == 0 || chunk_end > full_raw.len() {
                    return;
                }
                let raw = &full_raw[chunk_offset..chunk_end];
                let Ok(info) = fmt_proc.lock() else {
                    return;
                };
                let size = info.size();
                let (w, h) = (size.width, size.height);
                if w == 0 || h == 0 {
                    return;
                }
                let Some(row_bytes) = (w as usize).checked_mul(4) else {
                    return;
                };
                if chunk_stride < row_bytes {
                    return;
                }
                let stride = chunk_stride;
                let Some(required_raw) = stride.checked_mul(h as usize) else {
                    return;
                };
                if raw.len() < required_raw {
                    return;
                }

                let is_rgba = matches!(info.format(), VideoFormat::RGBA | VideoFormat::RGBx);
                let Some(total_bytes) = row_bytes.checked_mul(h as usize) else {
                    return;
                };
                // Reuse recycled heap buffer inside PipeWire's real-time callback.
                let mut bgra = mailbox
                    .recycled
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take())
                    .unwrap_or_default();
                if bgra.len() != total_bytes {
                    bgra.resize(total_bytes, 0);
                }

                if !is_rgba && stride == row_bytes {
                    bgra.copy_from_slice(&raw[..total_bytes]);
                } else {
                    for y in 0..(h as usize) {
                        let src = &raw[y * stride..y * stride + row_bytes];
                        let dst = &mut bgra[y * row_bytes..(y + 1) * row_bytes];
                        if is_rgba {
                            let (dst_chunks, _) = dst.as_chunks_mut::<4>();
                            let (src_chunks, _) = src.as_chunks::<4>();
                            for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                                dst_px[0] = src_px[2];
                                dst_px[1] = src_px[1];
                                dst_px[2] = src_px[0];
                                dst_px[3] = 255;
                            }
                        } else {
                            dst.copy_from_slice(src);
                        }
                    }
                }

                if let Ok(mut slot) = mailbox.latest.lock() {
                    let evicted = slot.replace(BgraFrame {
                        width: w,
                        height: h,
                        stride: row_bytes,
                        data: bgra,
                    });
                    if let Some(old) = evicted
                        && let Ok(mut rec) = mailbox.recycled.lock()
                    {
                        *rec = Some(old.data);
                    }
                    mailbox.notify.notify_one();
                }
            })
            .register()?;

        let obj = pw::spa::pod::object!(
            pw::spa::utils::SpaTypes::ObjectParamFormat,
            pw::spa::param::ParamType::EnumFormat,
            pw::spa::pod::property!(
                pw::spa::param::format::FormatProperties::MediaType,
                Id,
                pw::spa::param::format::MediaType::Video
            ),
            pw::spa::pod::property!(
                pw::spa::param::format::FormatProperties::MediaSubtype,
                Id,
                pw::spa::param::format::MediaSubtype::Raw
            ),
            pw::spa::pod::property!(
                pw::spa::param::format::FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA
            ),
        );
        let values = pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(obj),
        )
        .map_err(|e| anyhow!("PipeWire pod serialize failed: {e:?}"))?
        .0
        .into_inner();
        let mut params = [Pod::from_bytes(&values).ok_or_else(|| anyhow!("invalid PipeWire pod"))?];

        stream.connect(
            Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;

        mainloop.run();
        Ok(())
    }
}

#[cfg(not(feature = "wayland-pipewire"))]
mod pw_capture {
    use super::*;

    pub struct WaylandCapturer {
        guard: Arc<PortalSessionGuard>,
        _pw_fd: OwnedFd,
        dims: (u32, u32),
    }

    impl WaylandCapturer {
        pub(super) fn start(guard: Arc<PortalSessionGuard>, pw_fd: OwnedFd) -> Result<Self> {
            let active = guard.active_stream();
            let dims = (active.display.width, active.display.height);
            Ok(Self {
                guard,
                _pw_fd: pw_fd,
                dims,
            })
        }
    }

    impl ScreenCapturer for WaylandCapturer {
        fn dimensions(&self) -> (u32, u32) {
            self.dims
        }

        fn displays(&self) -> Vec<DisplayInfo> {
            self.guard.streams.iter().map(|s| s.display.clone()).collect()
        }

        fn active_display_index(&self) -> u32 {
            self.guard.active_index.load(Ordering::Relaxed) as u32
        }

        fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
            anyhow::bail!(
                "PipeWire capture support was not compiled in; rebuild on Linux with `--features wayland-pipewire` (requires pipewire-devel / libpipewire-0.3-dev)"
            )
        }
    }
}

pub use pw_capture::WaylandCapturer;
