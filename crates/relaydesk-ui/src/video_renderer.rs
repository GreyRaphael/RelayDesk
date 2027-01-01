#[cfg(not(target_os = "windows"))]
use nsh_gpu::{GpuContext, GpuFrame, GpuRenderer, GpuWaker, wgpu};
use relaydesk_core::codec::BgraFrame;
#[cfg(not(target_os = "windows"))]
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// Registered NSH native component name used on Windows to render remote frames directly onto
/// the window's Direct2D / D3D11 device (bypassing `wgpu` D3D12 / headless OpenGL readback).
pub const NATIVE_VIDEO_COMPONENT_NAME: &str = "relaydesk.video";

static NEXT_HUB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_WAKER_TOKEN: AtomicU64 = AtomicU64::new(1);

fn hub_registry() -> &'static Mutex<HashMap<u64, Weak<VideoFrameHub>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Weak<VideoFrameHub>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Display scaling mode for the remote desktop surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScaleMode {
    /// Fit entire remote screen inside the viewport preserving aspect ratio (with optional mobile zoom/pan).
    #[default]
    Fit,
    /// Native 1:1 physical pixel mapping (centered, with pan support).
    Original1to1,
}

#[derive(Debug, Clone)]
pub struct CursorBitmap {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub bgra: Vec<u8>,
}

/// Viewport transform parameters computed identically for both GPU rendering and pointer hit-testing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoViewportRect {
    /// Top-left corner of the rendered remote image inside the canvas (points).
    pub x: f32,
    pub y: f32,
    /// Rendered size of the remote image inside the canvas (points).
    pub w: f32,
    pub h: f32,
}

/// Input geometry and transform parameters for computing a [`VideoViewportRect`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportParams {
    pub canvas_w: f32,
    pub canvas_h: f32,
    pub scale: f32,
    pub remote_w: u32,
    pub remote_h: u32,
    pub mode: ScaleMode,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
}

impl VideoViewportRect {
    /// Compute the destination rectangle of a `remote_w x remote_h` frame inside a
    /// `canvas_w x canvas_h` viewport (in logical points at `scale` pixels/point),
    /// applying [`ScaleMode`] plus user zoom & pan offsets.
    pub fn compute(p: ViewportParams) -> Self {
        let cw = p.canvas_w.max(1.0);
        let ch = p.canvas_h.max(1.0);
        let rw = p.remote_w.max(1) as f32;
        let rh = p.remote_h.max(1) as f32;
        let scale = p.scale.max(0.5);
        let zoom = p.zoom.clamp(1.0, 5.0);

        let (base_w, base_h) = match p.mode {
            ScaleMode::Fit => {
                let s = (cw / rw).min(ch / rh);
                (rw * s, rh * s)
            }
            ScaleMode::Original1to1 => (rw / scale, rh / scale),
        };

        let w = base_w * zoom;
        let h = base_h * zoom;
        let max_pan_x = (w - cw).max(0.0) * 0.5;
        let max_pan_y = (h - ch).max(0.0) * 0.5;
        let clamped_px = p.pan_x.clamp(-max_pan_x, max_pan_x);
        let clamped_py = p.pan_y.clamp(-max_pan_y, max_pan_y);
        let x = (cw - w) * 0.5 + clamped_px;
        let y = (ch - h) * 0.5 + clamped_py;
        Self { x, y, w, h }
    }

    /// Clamp `(pan_x, pan_y)` to the valid viewport panning range for the current scale & zoom.
    pub fn clamp_pan(p: ViewportParams) -> (f32, f32) {
        let cw = p.canvas_w.max(1.0);
        let ch = p.canvas_h.max(1.0);
        let rw = p.remote_w.max(1) as f32;
        let rh = p.remote_h.max(1) as f32;
        let scale = p.scale.max(0.5);
        let zoom = p.zoom.clamp(1.0, 5.0);
        let (base_w, base_h) = match p.mode {
            ScaleMode::Fit => {
                let s = (cw / rw).min(ch / rh);
                (rw * s, rh * s)
            }
            ScaleMode::Original1to1 => (rw / scale, rh / scale),
        };
        let max_pan_x = (base_w * zoom - cw).max(0.0) * 0.5;
        let max_pan_y = (base_h * zoom - ch).max(0.0) * 0.5;
        (
            p.pan_x.clamp(-max_pan_x, max_pan_x),
            p.pan_y.clamp(-max_pan_y, max_pan_y),
        )
    }

    /// Apply a pinch-zoom (`scale_factor`) anchored around the canvas-local focal point
    /// `(focal_x, focal_y)` plus a two-finger translation `(pan_dx, pan_dy)`.
    ///
    /// Keeps the remote-desktop pixel under `(focal_x - pan_dx, focal_y - pan_dy)` pinned to
    /// `(focal_x, focal_y)` after scaling, then clamps `(pan_x, pan_y)` to valid bounds.
    /// Returns `(new_zoom, clamped_pan_x, clamped_pan_y)`.
    pub fn zoom_pan_around_focal(
        params: ViewportParams,
        scale_factor: f32,
        focal_x: f32,
        focal_y: f32,
        pan_dx: f32,
        pan_dy: f32,
    ) -> (f32, f32, f32) {
        let old_zoom = params.zoom.clamp(1.0, 5.0);
        let new_zoom = (old_zoom * scale_factor).clamp(1.0, 5.0);
        let ratio = new_zoom / old_zoom;

        let cw = params.canvas_w.max(1.0);
        let ch = params.canvas_h.max(1.0);
        let old_vp = Self::compute(params);
        let old_img_cx = old_vp.x + old_vp.w * 0.5;
        let old_img_cy = old_vp.y + old_vp.h * 0.5;

        let prev_fx = focal_x - pan_dx;
        let prev_fy = focal_y - pan_dy;
        let new_img_cx = focal_x - (prev_fx - old_img_cx) * ratio;
        let new_img_cy = focal_y - (prev_fy - old_img_cy) * ratio;

        let (clamped_x, clamped_y) = Self::clamp_pan(ViewportParams {
            zoom: new_zoom,
            pan_x: new_img_cx - cw * 0.5,
            pan_y: new_img_cy - ch * 0.5,
            ..params
        });
        (new_zoom, clamped_x, clamped_y)
    }

    /// Map a canvas-local point `(px, py)` (in points) into normalized remote coordinates `[0.0, 1.0]`.
    pub fn point_to_norm(self, px: f32, py: f32) -> (f32, f32) {
        let nx = ((px - self.x) / self.w.max(1.0)).clamp(0.0, 1.0);
        let ny = ((py - self.y) / self.h.max(1.0)).clamp(0.0, 1.0);
        (nx, ny)
    }
}

type ExternalWakeCallback = Arc<dyn Fn() + Send + Sync>;
#[cfg(not(target_os = "windows"))]
type HubWakers = (Option<GpuWaker>, Option<ExternalWakeCallback>);
#[cfg(target_os = "windows")]
type HubWakers = Option<ExternalWakeCallback>;

struct ExternalWaker {
    token: u64,
    callback: ExternalWakeCallback,
}

struct SharedVideoState {
    frame: Option<Arc<BgraFrame>>,
    frame_gen: u64,
    cursor_shape: Option<CursorBitmap>,
    cursor_gen: u64,
    cursor_pos: (f32, f32, bool),
    mobile_cursor_dot: bool,
    scale_mode: ScaleMode,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    #[cfg(not(target_os = "windows"))]
    waker: Option<GpuWaker>,
    external_waker: Option<ExternalWaker>,
}

/// Snapshot of pending uploads and viewport state fetched once per render pass.
pub struct VideoFrameSnapshot {
    pub pending_frame: Option<(u64, Arc<BgraFrame>)>,
    pub pending_cursor: Option<(u64, CursorBitmap)>,
    pub cursor_pos: (f32, f32, bool),
    pub mobile_cursor_dot: bool,
    pub scale_mode: ScaleMode,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
}

/// Thread-safe bridge between the Tokio `ViewerEvent` stream and the platform video renderer
/// (NSH `wgpu` on Android/Linux, or Direct2D `NativeComponent` on Windows).
/// Calling [`Self::push_frame`] wakes the active renderer on demand without 60 Hz idle polling.
pub struct VideoFrameHub {
    id: u64,
    inner: Mutex<SharedVideoState>,
}

impl Default for VideoFrameHub {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VideoFrameHub {
    fn drop(&mut self) {
        if let Ok(mut reg) = hub_registry().lock() {
            reg.remove(&self.id);
        }
    }
}

impl VideoFrameHub {
    pub fn new() -> Self {
        Self {
            id: NEXT_HUB_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(SharedVideoState {
                frame: None,
                frame_gen: 0,
                cursor_shape: None,
                cursor_gen: 0,
                cursor_pos: (0.5, 0.5, false),
                mobile_cursor_dot: false,
                scale_mode: ScaleMode::Fit,
                zoom: 1.0,
                pan_x: 0.0,
                pan_y: 0.0,
                #[cfg(not(target_os = "windows"))]
                waker: None,
                external_waker: None,
            }),
        }
    }

    /// Register `hub` in the process-local weak lookup table and return its stable ID so a
    /// platform [`nsh_core::prelude::native`] view can resolve it by prop without holding a strong
    /// reference cycle. Automatically unregistered when the hub drops.
    pub fn register(hub: &Arc<Self>) -> u64 {
        if let Ok(mut reg) = hub_registry().lock() {
            reg.insert(hub.id, Arc::downgrade(hub));
        }
        hub.id
    }

    /// Resolve a previously registered [`VideoFrameHub`] by its ID.
    pub fn lookup(id: u64) -> Option<Arc<Self>> {
        let mut reg = hub_registry().lock().ok()?;
        let found = reg.get(&id).and_then(Weak::upgrade);
        if found.is_none() {
            reg.remove(&id);
        }
        found
    }

    /// Attach a thread-safe redraw callback (used by Windows Direct2D `NativeComponent`).
    /// Returns a registration token that should be passed to [`Self::clear_external_waker`] on drop.
    pub fn set_external_waker(&self, callback: ExternalWakeCallback) -> u64 {
        let token = NEXT_WAKER_TOKEN.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.inner.lock() {
            g.external_waker = Some(ExternalWaker { token, callback });
        }
        token
    }

    /// Detach the external redraw callback only if `token` still matches the active registration.
    pub fn clear_external_waker(&self, token: u64) {
        if let Ok(mut g) = self.inner.lock()
            && g.external_waker.as_ref().is_some_and(|w| w.token == token)
        {
            g.external_waker = None;
        }
    }

    fn take_wakers(guard: &SharedVideoState) -> HubWakers {
        #[cfg(not(target_os = "windows"))]
        {
            (
                guard.waker.clone(),
                guard.external_waker.as_ref().map(|w| Arc::clone(&w.callback)),
            )
        }
        #[cfg(target_os = "windows")]
        {
            guard.external_waker.as_ref().map(|w| Arc::clone(&w.callback))
        }
    }

    fn fire_wakers(wakers: HubWakers) {
        #[cfg(not(target_os = "windows"))]
        {
            if let Some(w) = wakers.0 {
                w.wake();
            }
            if let Some(cb) = wakers.1 {
                cb();
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(cb) = wakers {
            cb();
        }
    }

    pub fn push_frame(&self, frame: BgraFrame) {
        let frame = Arc::new(frame);
        let wakers = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.frame = Some(frame);
            g.frame_gen = g.frame_gen.wrapping_add(1);
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    pub fn set_cursor_shape(
        &self,
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        bgra: Vec<u8>,
    ) {
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return;
        }
        let wakers = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.cursor_shape = Some(CursorBitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                bgra,
            });
            g.cursor_gen = g.cursor_gen.wrapping_add(1);
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    pub fn set_cursor_pos(&self, x_norm: f32, y_norm: f32, visible: bool) {
        let wakers = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.cursor_pos = (x_norm.clamp(0.0, 1.0), y_norm.clamp(0.0, 1.0), visible);
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    pub fn set_mobile_cursor_dot(&self, enabled: bool) {
        let wakers = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.mobile_cursor_dot = enabled;
            if enabled {
                g.cursor_pos.2 = true;
            }
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    pub fn set_view_transform(&self, scale_mode: ScaleMode, zoom: f32, pan_x: f32, pan_y: f32) {
        let wakers = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.scale_mode = scale_mode;
            g.zoom = zoom.clamp(1.0, 5.0);
            g.pan_x = pan_x;
            g.pan_y = pan_y;
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    pub fn request_redraw(&self) {
        let wakers = {
            let Ok(g) = self.inner.lock() else {
                return;
            };
            Self::take_wakers(&g)
        };
        Self::fire_wakers(wakers);
    }

    /// Snapshot pending video/cursor uploads and transform state under a short mutex lock.
    /// Uses O(1) `Arc::clone` for the video frame so large BGRA buffers are never copied under lock.
    pub fn snapshot_for_render(
        &self,
        uploaded_frame_gen: u64,
        uploaded_cursor_gen: u64,
    ) -> Option<VideoFrameSnapshot> {
        let g = self.inner.lock().ok()?;
        let pending_frame = if g.frame_gen != uploaded_frame_gen {
            g.frame.clone().map(|f| (g.frame_gen, f))
        } else {
            None
        };
        let pending_cursor = if g.cursor_gen != uploaded_cursor_gen {
            g.cursor_shape.clone().map(|c| (g.cursor_gen, c))
        } else {
            None
        };
        Some(VideoFrameSnapshot {
            pending_frame,
            pending_cursor,
            cursor_pos: g.cursor_pos,
            mobile_cursor_dot: g.mobile_cursor_dot,
            scale_mode: g.scale_mode,
            zoom: g.zoom,
            pan_x: g.pan_x,
            pan_y: g.pan_y,
        })
    }

    pub fn remote_dimensions(&self) -> (u32, u32) {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.frame.as_ref().map(|f| (f.width, f.height)))
            .unwrap_or((1920, 1080))
    }

    pub fn view_transform(&self) -> (ScaleMode, f32, f32, f32) {
        self.inner
            .lock()
            .map(|g| (g.scale_mode, g.zoom, g.pan_x, g.pan_y))
            .unwrap_or((ScaleMode::Fit, 1.0, 0.0, 0.0))
    }
}

/// Uniform buffer passed to the remote-desktop WGSL shader (16-byte aligned).
#[cfg(not(target_os = "windows"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct VideoUniforms {
    /// Destination rect in normalized canvas UV space: `(x0, y0, width, height)`.
    rect: [f32; 4],
    /// Cursor rect in normalized remote-frame UV space: `(x0, y0, width, height)`.
    cursor_rect: [f32; 4],
    /// `(has_video, has_cursor_bitmap, show_mobile_dot, canvas_aspect_w_over_h)`.
    flags: [f32; 4],
    /// Mobile mouse-mode pointer dot in canvas UV space: `(dot_u, dot_v, radius_v, 0.0)`.
    mobile_dot: [f32; 4],
}

#[cfg(not(target_os = "windows"))]
impl VideoUniforms {
    fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }
}

#[cfg(not(target_os = "windows"))]
const VIDEO_WGSL: &str = r#"
struct Uniforms {
    rect: vec4<f32>,
    cursor_rect: vec4<f32>,
    flags: vec4<f32>,
    mobile_dot: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var video_tex: texture_2d<f32>;
@group(0) @binding(2) var cursor_tex: texture_2d<f32>;
@group(0) @binding(3) var tex_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    // Full-screen triangle covering [0, 1] UV.
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    let xy = p[idx];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>((xy.x + 1.0) * 0.5, (1.0 - xy.y) * 0.5);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let bg = vec4<f32>(0.043, 0.059, 0.090, 1.0);
    if u.flags.x < 0.5 {
        return bg;
    }
    let rx = (in.uv.x - u.rect.x) / max(u.rect.z, 1e-5);
    let ry = (in.uv.y - u.rect.y) / max(u.rect.w, 1e-5);
    var color = bg.rgb;
    if rx >= 0.0 && rx <= 1.0 && ry >= 0.0 && ry <= 1.0 {
        // Uploaded as Rgba8Unorm from raw BGRA bytes so it works on 100% of Android GLES/Vulkan/D3D12
        // GPUs with zero CPU swizzle: channel .b is R, .g is G, .r is B.
        let raw = textureSample(video_tex, tex_sampler, vec2<f32>(rx, ry));
        color = vec3<f32>(raw.b, raw.g, raw.r);

        if u.flags.y > 0.5 {
            let cx = (rx - u.cursor_rect.x) / max(u.cursor_rect.z, 1e-5);
            let cy = (ry - u.cursor_rect.y) / max(u.cursor_rect.w, 1e-5);
            if cx >= 0.0 && cx <= 1.0 && cy >= 0.0 && cy <= 1.0 {
                let craw = textureSample(cursor_tex, tex_sampler, vec2<f32>(cx, cy));
                let crgb = vec3<f32>(craw.b, craw.g, craw.r);
                color = mix(color, crgb, craw.a);
            }
        }
    }

    // Crisp RustDesk-style blue pointer dot on mobile mouse mode (always legible over any screen).
    if u.flags.z > 0.5 {
        let ddx = (in.uv.x - u.mobile_dot.x) * u.flags.w;
        let ddy = in.uv.y - u.mobile_dot.y;
        let dist = sqrt(ddx * ddx + ddy * ddy);
        let r = u.mobile_dot.z;
        if dist < r * 1.28 {
            let outer_a = smoothstep(r * 1.28, r * 1.06, dist);
            let inner_a = smoothstep(r * 1.00, r * 0.80, dist);
            let ring_col = vec3<f32>(0.97, 0.98, 1.0);
            let core_col = vec3<f32>(0.145, 0.455, 0.980);
            let dot_col = mix(ring_col, core_col, inner_a);
            color = mix(color, dot_col, outer_a * 0.92);
        }
    }

    return vec4<f32>(color, 1.0);
}
"#;

/// `nsh-gpu` renderer uploading decoded BGRA frames directly to a `wgpu::Texture`
/// and presenting to the native surface (Android `TextureView`, Windows D3D12->D3D11, Linux Vulkan).
#[cfg(not(target_os = "windows"))]
pub struct RemoteVideoRenderer {
    hub: Arc<VideoFrameHub>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    pipeline_layout: Option<wgpu::PipelineLayout>,
    shader_module: Option<wgpu::ShaderModule>,
    pipeline: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    uniform_buf: Option<wgpu::Buffer>,
    sampler: Option<wgpu::Sampler>,
    video_tex: Option<(u32, u32, wgpu::Texture, wgpu::TextureView)>,
    cursor_tex: Option<(u32, u32, wgpu::Texture, wgpu::TextureView)>,
    bind_group: Option<wgpu::BindGroup>,
    uploaded_frame_gen: u64,
    uploaded_cursor_gen: u64,
    cursor_meta: (u32, u32, u32, u32), // (w, h, hot_x, hot_y)
    has_video: bool,
    has_cursor: bool,
}

#[cfg(not(target_os = "windows"))]
impl RemoteVideoRenderer {
    pub fn new(hub: Arc<VideoFrameHub>) -> Self {
        Self {
            hub,
            bind_group_layout: None,
            pipeline_layout: None,
            shader_module: None,
            pipeline: None,
            uniform_buf: None,
            sampler: None,
            video_tex: None,
            cursor_tex: None,
            bind_group: None,
            uploaded_frame_gen: 0,
            uploaded_cursor_gen: 0,
            cursor_meta: (1, 1, 0, 0),
            has_video: false,
            has_cursor: false,
        }
    }

    fn make_texture(
        device: &wgpu::Device,
        label: &str,
        width: u32,
        height: u32,
    ) -> (u32, u32, wgpu::Texture, wgpu::TextureView) {
        let w = width.max(1);
        let h = height.max(1);
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        (w, h, tex, view)
    }

    fn rebuild_bind_group(&mut self, device: &wgpu::Device) {
        let (Some(layout), Some(ubuf), Some(sampler), Some((_, _, _, vview)), Some((_, _, _, cview))) = (
            self.bind_group_layout.as_ref(),
            self.uniform_buf.as_ref(),
            self.sampler.as_ref(),
            self.video_tex.as_ref(),
            self.cursor_tex.as_ref(),
        ) else {
            return;
        };
        self.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("relaydesk-video-bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ubuf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(vview),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(cview),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        }));
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.pipeline.as_ref().is_some_and(|(f, _)| *f == format) {
            return;
        }
        let (Some(layout), Some(module)) =
            (self.pipeline_layout.as_ref(), self.shader_module.as_ref())
        else {
            return;
        };
        let pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("relaydesk-video-pipeline"),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        self.pipeline = Some((format, pipe));
    }
}

#[cfg(not(target_os = "windows"))]
impl GpuRenderer for RemoteVideoRenderer {
    fn prepare(&mut self, cx: &GpuContext<'_>) {
        if let Ok(mut g) = self.hub.inner.lock() {
            g.waker = Some(cx.waker());
        }
        let device = cx.device();

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("relaydesk-video-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("relaydesk-video-pl"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("relaydesk-video-wgsl"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(VIDEO_WGSL)),
        });

        let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("relaydesk-video-uniforms"),
            size: std::mem::size_of::<VideoUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("relaydesk-video-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let vtex = Self::make_texture(device, "relaydesk-video-tex", 1, 1);
        let ctex = Self::make_texture(device, "relaydesk-cursor-tex", 1, 1);

        self.bind_group_layout = Some(bgl);
        self.pipeline_layout = Some(pl);
        self.shader_module = Some(module);
        self.uniform_buf = Some(ubuf);
        self.sampler = Some(sampler);
        self.video_tex = Some(vtex);
        self.cursor_tex = Some(ctex);
        self.rebuild_bind_group(device);
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        let device = frame.device();
        let queue = frame.queue();
        self.ensure_pipeline(device, frame.format());

        // Snapshot pending video/cursor uploads quickly under lock.
        let Some(VideoFrameSnapshot {
            pending_frame,
            pending_cursor,
            cursor_pos,
            mobile_cursor_dot,
            scale_mode,
            zoom,
            pan_x,
            pan_y,
        }) = self
            .hub
            .snapshot_for_render(self.uploaded_frame_gen, self.uploaded_cursor_gen)
        else {
            return;
        };

        let mut need_rebind = false;

        if let Some((generation, bgra)) = pending_frame
            && bgra.width > 0 && bgra.height > 0 && bgra.stride >= (bgra.width as usize) * 4 {
                let realloc = self
                    .video_tex
                    .as_ref()
                    .is_none_or(|(w, h, _, _)| *w != bgra.width || *h != bgra.height);
                if realloc {
                    self.video_tex = Some(Self::make_texture(
                        device,
                        "relaydesk-video-tex",
                        bgra.width,
                        bgra.height,
                    ));
                    need_rebind = true;
                }
                if let Some((_, _, tex, _)) = self.video_tex.as_ref() {
                    let row_bytes = (bgra.width as usize) * 4;
                    let needed = bgra.stride * (bgra.height as usize);
                    if bgra.data.len() >= needed {
                        queue.write_texture(
                            tex.as_image_copy(),
                            &bgra.data[..needed],
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(bgra.stride as u32),
                                rows_per_image: Some(bgra.height),
                            },
                            wgpu::Extent3d {
                                width: bgra.width,
                                height: bgra.height,
                                depth_or_array_layers: 1,
                            },
                        );
                        self.has_video = true;
                    } else if bgra.data.len() >= row_bytes * (bgra.height as usize) {
                        queue.write_texture(
                            tex.as_image_copy(),
                            &bgra.data[..row_bytes * (bgra.height as usize)],
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(row_bytes as u32),
                                rows_per_image: Some(bgra.height),
                            },
                            wgpu::Extent3d {
                                width: bgra.width,
                                height: bgra.height,
                                depth_or_array_layers: 1,
                            },
                        );
                        self.has_video = true;
                    }
                }
                self.uploaded_frame_gen = generation;
            }

        if let Some((generation, cur)) = pending_cursor {
            let realloc = self
                .cursor_tex
                .as_ref()
                .is_none_or(|(w, h, _, _)| *w != cur.width || *h != cur.height);
            if realloc {
                self.cursor_tex = Some(Self::make_texture(
                    device,
                    "relaydesk-cursor-tex",
                    cur.width,
                    cur.height,
                ));
                need_rebind = true;
            }
            if let Some((_, _, tex, _)) = self.cursor_tex.as_ref() {
                let row_bytes = cur.width * 4;
                let total = (row_bytes as usize) * (cur.height as usize);
                if cur.bgra.len() >= total {
                    queue.write_texture(
                        tex.as_image_copy(),
                        &cur.bgra[..total],
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(row_bytes),
                            rows_per_image: Some(cur.height),
                        },
                        wgpu::Extent3d {
                            width: cur.width,
                            height: cur.height,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.cursor_meta = (cur.width, cur.height, cur.hotspot_x, cur.hotspot_y);
                    self.has_cursor = true;
                }
            }
            self.uploaded_cursor_gen = generation;
        }

        if need_rebind {
            self.rebuild_bind_group(device);
        }

        let (rw, rh) = self
            .video_tex
            .as_ref()
            .map(|(w, h, _, _)| (*w, *h))
            .unwrap_or((1, 1));
        let size = frame.size();
        let vp = VideoViewportRect::compute(ViewportParams {
            canvas_w: size.width.0,
            canvas_h: size.height.0,
            scale: frame.scale(),
            remote_w: rw,
            remote_h: rh,
            mode: scale_mode,
            zoom,
            pan_x,
            pan_y,
        });
        let cw = size.width.0.max(1.0);
        let ch = size.height.0.max(1.0);

        let (cur_w, cur_h, hot_x, hot_y) = self.cursor_meta;
        let show_cursor = self.has_cursor && cursor_pos.2;
        let cursor_rect = if show_cursor && rw > 0 && rh > 0 {
            let cw_u = cur_w as f32 / rw as f32;
            let ch_u = cur_h as f32 / rh as f32;
            let cx0 = cursor_pos.0 - (hot_x as f32 / rw as f32);
            let cy0 = cursor_pos.1 - (hot_y as f32 / rh as f32);
            [cx0, cy0, cw_u, ch_u]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };

        let show_mobile_dot = mobile_cursor_dot && self.has_video;
        let dot_u = (vp.x + cursor_pos.0 * vp.w) / cw;
        let dot_v = (vp.y + cursor_pos.1 * vp.h) / ch;
        let dot_radius_v = 6.5 / ch;

        let uniforms = VideoUniforms {
            rect: [vp.x / cw, vp.y / ch, vp.w / cw, vp.h / ch],
            cursor_rect,
            flags: [
                if self.has_video { 1.0 } else { 0.0 },
                if show_cursor { 1.0 } else { 0.0 },
                if show_mobile_dot { 1.0 } else { 0.0 },
                cw / ch,
            ],
            mobile_dot: [dot_u, dot_v, dot_radius_v, 0.0],
        };

        if let Some(ubuf) = self.uniform_buf.as_ref() {
            queue.write_buffer(ubuf, 0, uniforms.as_bytes());
        }

        let target = frame.target().clone();
        let mut pass = frame
            .encoder()
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("relaydesk-video-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.043,
                            g: 0.059,
                            b: 0.090,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        if let (Some((_, pipe)), Some(bg)) = (self.pipeline.as_ref(), self.bind_group.as_ref()) {
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Convert straight-alpha BGRA pixels (e.g. remote cursor shape) into premultiplied BGRA for
/// Direct2D `D2D1_ALPHA_MODE_PREMULTIPLIED` bitmaps.
pub fn premultiply_bgra(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    let (chunks, _) = src.as_chunks::<4>();
    dst.reserve(chunks.len() * 4);
    for &[b, g, r, a] in chunks {
        match a {
            0 => dst.extend_from_slice(&[0, 0, 0, 0]),
            255 => dst.extend_from_slice(&[b, g, r, 255]),
            _ => {
                let a16 = a as u16;
                dst.push(((b as u16 * a16 + 127) / 255) as u8);
                dst.push(((g as u16 * a16 + 127) / 255) as u8);
                dst.push(((r as u16 * a16 + 127) / 255) as u8);
                dst.push(a);
            }
        }
    }
}

/// Compute the destination rectangle `(left, top, right, bottom)` in canvas logical points for a
/// remote cursor bitmap rendered over `vp`, matching `VIDEO_WGSL`'s cursor placement 1:1.
pub fn compute_cursor_draw_rect(
    vp: VideoViewportRect,
    remote_w: u32,
    remote_h: u32,
    cursor_meta: (u32, u32, u32, u32),
    cursor_pos: (f32, f32),
) -> Option<(f32, f32, f32, f32)> {
    let (cur_w, cur_h, hot_x, hot_y) = cursor_meta;
    if remote_w == 0 || remote_h == 0 || cur_w == 0 || cur_h == 0 || vp.w <= 0.0 || vp.h <= 0.0 {
        return None;
    }
    let rw = remote_w as f32;
    let rh = remote_h as f32;
    let left = vp.x + (cursor_pos.0 - hot_x as f32 / rw) * vp.w;
    let top = vp.y + (cursor_pos.1 - hot_y as f32 / rh) * vp.h;
    let width = (cur_w as f32 / rw) * vp.w;
    let height = (cur_h as f32 / rh) * vp.h;
    Some((left, top, left + width, top + height))
}

/// Choose the closest remote display resolution matching the local viewport size & aspect ratio.
pub fn choose_best_resolution(
    modes: &[relaydesk_proto::DisplayResolution],
    local_w: u32,
    local_h: u32,
) -> Option<relaydesk_proto::DisplayResolution> {
    if modes.is_empty() || local_w == 0 || local_h == 0 {
        return None;
    }
    if let Some(exact) = modes.iter().find(|m| m.width == local_w && m.height == local_h) {
        return Some(*exact);
    }
    let target_aspect = local_w as f64 / local_h as f64;
    let target_area = (local_w as f64) * (local_h as f64);
    modes
        .iter()
        .copied()
        .filter(|m| m.width >= 800 && m.height >= 600)
        .min_by(|a, b| {
            let score = |m: &relaydesk_proto::DisplayResolution| {
                let aspect = m.width as f64 / m.height as f64;
                let aspect_diff = (aspect - target_aspect).abs();
                let area = (m.width as f64) * (m.height as f64);
                let size_penalty = if m.width <= local_w && m.height <= local_h {
                    ((target_area - area) / target_area).abs()
                } else {
                    0.5 + ((area - target_area) / target_area).abs()
                };
                aspect_diff * 4.0 + size_penalty
            };
            score(a)
                .partial_cmp(&score(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// Resolve the viewer's physical display size `(width, height)` from desktop monitor metadata
/// (preferring the window's active display, then the primary display, then the first display),
/// falling back to `canvas_bounds * scale_factor` on mobile or headless test environments.
pub fn resolve_viewer_physical_display_size(
    displays: &[nsh_core::desktop::Display],
    active_display: Option<nsh_core::desktop::DisplayId>,
    canvas_bounds: (f32, f32),
    scale_factor: f32,
) -> (u32, u32) {
    let pick = active_display
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first());
    if let Some(d) = pick {
        let sf = d.scale_factor.max(1.0);
        let w = (d.bounds.size.width.0 * sf).round();
        let h = (d.bounds.size.height.0 * sf).round();
        if w >= 320.0 && h >= 240.0 {
            return (w as u32, h as u32);
        }
    }
    let sf = scale_factor.max(1.0);
    let cw = (canvas_bounds.0 * sf).round().max(1.0) as u32;
    let ch = (canvas_bounds.1 * sf).round().max(1.0) as u32;
    (cw, ch)
}

/// Query the viewer's physical display size without subscribing (safe inside async event loops).
/// Pass the `WindowRef` captured inside `app_window("main")` so multi-monitor desktops read the
/// visible main window's active display rather than falling back to the hidden host window.
pub fn viewer_physical_display_size_untracked(
    window_ref: Option<&nsh_core::element::desktop::WindowRef>,
    canvas_bounds: (f32, f32),
) -> (u32, u32) {
    nsh_core::element::reactive::untracked(|| {
        let displays = nsh_core::element::desktop::displays();
        let active_id = window_ref
            .and_then(|w| w.state())
            .or_else(nsh_core::element::desktop::window_state)
            .and_then(|s| s.display);
        let sf = nsh_core::prelude::pixel_ratio().max(1.0);
        resolve_viewer_physical_display_size(&displays, active_id, canvas_bounds, sf)
    })
}

/// Reactive query for the viewer's physical display size (updates UI if monitor layout changes).
pub fn viewer_physical_display_size(canvas_bounds: (f32, f32)) -> (u32, u32) {
    let displays = nsh_core::element::desktop::displays();
    let active_id = nsh_core::element::desktop::window_state().and_then(|s| s.display);
    let sf = nsh_core::prelude::pixel_ratio().max(1.0);
    resolve_viewer_physical_display_size(&displays, active_id, canvas_bounds, sf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessAutoResAction {
    None,
    Switch(relaydesk_proto::DisplayResolution),
    WarnOnly,
}

/// Decide whether a headless remote session should auto-upgrade its resolution or warn that the
/// host GPU driver only exposes a tiny mode (such as `640x480`).
pub fn decide_headless_auto_res(
    is_headless: bool,
    cur: (u32, u32),
    target: (u32, u32),
    modes: &[relaydesk_proto::DisplayResolution],
    already_switched: bool,
    already_warned: bool,
) -> HeadlessAutoResAction {
    let (cur_w, cur_h) = cur;
    let (target_w, target_h) = target;
    let cur_area = (cur_w as u64) * (cur_h as u64);
    let target_area = (target_w as u64) * (target_h as u64);
    if !is_headless
        || cur_w == 0
        || cur_h == 0
        || cur_w > 1280
        || cur_h > 800
        || target_w.max(target_h) < 1024
        || target_area <= cur_area
    {
        return HeadlessAutoResAction::None;
    }
    if let Some(best) = choose_best_resolution(modes, target_w, target_h)
        && (best.width as u64) * (best.height as u64) > cur_area
    {
        return if already_switched {
            HeadlessAutoResAction::None
        } else {
            HeadlessAutoResAction::Switch(best)
        };
    }
    if already_warned || cur_w > 800 || cur_h > 600 {
        HeadlessAutoResAction::None
    } else {
        HeadlessAutoResAction::WarnOnly
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relaydesk_proto::DisplayResolution;

    #[test]
    fn viewport_fit_and_norm_mapping_are_exact() {
        // 16:9 remote inside 16:10 viewport -> letterboxed top/bottom
        let r = VideoViewportRect::compute(ViewportParams {
            canvas_w: 1600.0,
            canvas_h: 1000.0,
            scale: 1.0,
            remote_w: 1920,
            remote_h: 1080,
            mode: ScaleMode::Fit,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        });
        assert!((r.w - 1600.0).abs() < 0.01);
        assert!((r.h - 900.0).abs() < 0.01);
        assert!((r.y - 50.0).abs() < 0.01);

        let (nx, ny) = r.point_to_norm(800.0, 500.0);
        assert!((nx - 0.5).abs() < 0.001);
        assert!((ny - 0.5).abs() < 0.001);
    }

    #[test]
    fn focal_zoom_pan_pins_bottom_left_point_and_clamps_edges() {
        // 1. Landscape phone (800x400) viewing 1920x1080 remote screen:
        //    at 2x zoom both axes overflow, so pinching around (u=0.2, v=0.85) pins both X and Y.
        let land = ViewportParams {
            canvas_w: 800.0,
            canvas_h: 400.0,
            scale: 3.0,
            remote_w: 1920,
            remote_h: 1080,
            mode: ScaleMode::Fit,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        };
        let old_land = VideoViewportRect::compute(land);
        let lfx = old_land.x + 0.2 * old_land.w;
        let lfy = old_land.y + 0.85 * old_land.h;
        let (nz, npx, npy) =
            VideoViewportRect::zoom_pan_around_focal(land, 2.0, lfx, lfy, 0.0, 0.0);
        assert!((nz - 2.0).abs() < 1e-4);
        let new_land = VideoViewportRect::compute(ViewportParams {
            zoom: nz,
            pan_x: npx,
            pan_y: npy,
            ..land
        });
        let (u_after, v_after) = new_land.point_to_norm(lfx, lfy);
        assert!(
            (u_after - 0.2).abs() < 1e-3 && (v_after - 0.85).abs() < 1e-3,
            "landscape bottom-left focal point must stay pinned, got ({u_after}, {v_after})"
        );

        // 2. Simultaneous pinch + pan carries the original pixel to the new midpoint.
        let (nz3, npx3, npy3) =
            VideoViewportRect::zoom_pan_around_focal(land, 2.0, lfx + 15.0, lfy - 20.0, 15.0, -20.0);
        let vp3 = VideoViewportRect::compute(ViewportParams {
            zoom: nz3,
            pan_x: npx3,
            pan_y: npy3,
            ..land
        });
        let (u3, v3) = vp3.point_to_norm(lfx + 15.0, lfy - 20.0);
        assert!(
            (u3 - 0.2).abs() < 1e-3 && (v3 - 0.85).abs() < 1e-3,
            "pinch+pan must carry original remote point to new midpoint, got ({u3}, {v3})"
        );

        // 3. Portrait phone (400x800, 16:9 base=400x225):
        //    - At 1x (unzoomed), pan stays locked at (0, 0) (no black-bar drift).
        //    - Zooming smoothly across h == ch (~3.55x) keeps pan_y monotonic with zero snap-back,
        //      and pins horizontal X at u=0.1 throughout.
        let port = ViewportParams {
            canvas_w: 400.0,
            canvas_h: 800.0,
            scale: 3.0,
            remote_w: 1920,
            remote_h: 1080,
            mode: ScaleMode::Fit,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        };
        assert_eq!(
            VideoViewportRect::clamp_pan(ViewportParams {
                pan_x: 50.0,
                pan_y: 120.0,
                ..port
            }),
            (0.0, 0.0),
            "unzoomed 1x portrait must stay centered with zero letterbox drift"
        );
        let mut cur = port;
        let pfx = 40.0; // u = 0.1
        let pfy = 500.0; // bottom area
        let mut prev_py = 0.0_f32;
        for _ in 0..8 {
            let (z, px_n, py_n) =
                VideoViewportRect::zoom_pan_around_focal(cur, 1.2, pfx, pfy, 0.0, 0.0);
            // Once h > ch, pan_y grows strictly negative (towards bottom) without snapping back to 0.
            assert!(
                py_n <= prev_py + 1e-3,
                "portrait pan_y must be monotonic across h == ch (prev={prev_py}, next={py_n}, z={z})"
            );
            prev_py = py_n;
            cur = ViewportParams {
                zoom: z,
                pan_x: px_n,
                pan_y: py_n,
                ..cur
            };
        }
        assert!(cur.zoom > 4.0 && cur.pan_y < -10.0);
        let port_vp = VideoViewportRect::compute(cur);
        let (u_port, _) = port_vp.point_to_norm(pfx, pfy);
        assert!(
            (u_port - 0.1).abs() < 1e-2,
            "portrait horizontal bottom-left focal point must stay pinned, got u={u_port}"
        );

        // 4. Pinching further past max zoom (5.0) with pan=0 must NOT drift pan.
        let at_max = ViewportParams {
            zoom: 5.0,
            pan_x: 100.0,
            pan_y: -50.0,
            ..land
        };
        let (nz2, npx2, npy2) =
            VideoViewportRect::zoom_pan_around_focal(at_max, 1.2, 120.0, 340.0, 0.0, 0.0);
        assert!((nz2 - 5.0).abs() < 1e-4);
        assert!((npx2 - 100.0).abs() < 1e-3);
        assert!((npy2 - (-50.0)).abs() < 1e-3);
    }

    #[test]
    fn choose_best_resolution_prefers_exact_and_matching_aspect() {
        let modes = vec![
            DisplayResolution { width: 2560, height: 1440 },
            DisplayResolution { width: 1920, height: 1080 },
            DisplayResolution { width: 1280, height: 1024 },
            DisplayResolution { width: 1024, height: 768 },
        ];
        assert_eq!(
            choose_best_resolution(&modes, 2560, 1440),
            Some(DisplayResolution { width: 2560, height: 1440 })
        );
        assert_eq!(
            choose_best_resolution(&modes, 2048, 1152),
            Some(DisplayResolution { width: 1920, height: 1080 })
        );
    }

    #[test]
    fn video_frame_hub_shares_arc_without_deep_copy() {
        let hub = VideoFrameHub::new();
        let frame = BgraFrame::from_tight(4, 2, vec![0x42; 4 * 2 * 4]).expect("valid frame");
        hub.push_frame(frame);

        let (gen1, first) = {
            let g = hub.inner.lock().expect("lock hub");
            (g.frame_gen, g.frame.clone().expect("frame present"))
        };
        let second = {
            let g = hub.inner.lock().expect("lock hub");
            g.frame.clone().expect("frame still present for remount")
        };

        assert_eq!(gen1, 1);
        assert_eq!(hub.remote_dimensions(), (4, 2));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(Arc::strong_count(&first), 3); // hub + first + second
    }

    #[test]
    fn video_frame_hub_registry_waker_and_helpers_work_cleanly() {
        use std::sync::atomic::AtomicUsize;

        let hub = Arc::new(VideoFrameHub::new());
        let id = VideoFrameHub::register(&hub);
        assert!(VideoFrameHub::lookup(id).is_some_and(|h| Arc::ptr_eq(&h, &hub)));

        let wakes = Arc::new(AtomicUsize::new(0));
        let w1 = Arc::clone(&wakes);
        let tok1 = hub.set_external_waker(Arc::new(move || {
            w1.fetch_add(1, Ordering::Relaxed);
        }));
        let frame = BgraFrame::from_tight(8, 4, vec![0x7f; 8 * 4 * 4]).expect("valid frame");
        hub.push_frame(frame);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // Replacing the waker protects the new registration when the old token clears.
        let wakes2 = Arc::new(AtomicUsize::new(0));
        let w2 = Arc::clone(&wakes2);
        let tok2 = hub.set_external_waker(Arc::new(move || {
            w2.fetch_add(1, Ordering::Relaxed);
        }));
        hub.clear_external_waker(tok1);
        hub.request_redraw();
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(wakes2.load(Ordering::Relaxed), 1);
        hub.clear_external_waker(tok2);
        hub.request_redraw();
        assert_eq!(wakes2.load(Ordering::Relaxed), 1);

        let snap = hub.snapshot_for_render(0, 0).expect("snapshot");
        assert_eq!(snap.pending_frame.as_ref().map(|(g, _)| *g), Some(1));
        assert!(hub.snapshot_for_render(1, 0).expect("snapshot2").pending_frame.is_none());

        drop(hub);
        assert!(VideoFrameHub::lookup(id).is_none());

        // Premultiply straight-alpha BGRA pixels.
        let mut out = Vec::new();
        premultiply_bgra(&[200, 100, 50, 0, 200, 100, 50, 255, 200, 100, 50, 128], &mut out);
        assert_eq!(out, vec![0, 0, 0, 0, 200, 100, 50, 255, 100, 50, 25, 128]);

        // Cursor rect placement in Fit viewport.
        let vp = VideoViewportRect {
            x: 100.0,
            y: 50.0,
            w: 960.0,
            h: 540.0,
        };
        let (l, t, r, b) = compute_cursor_draw_rect(vp, 1920, 1080, (32, 32, 4, 8), (0.5, 0.5))
            .expect("valid cursor rect");
        // Scale is 0.5x: center=(580, 320), hotspot=(-2, -4), size=(16, 16)
        assert!((l - 578.0).abs() < 0.01);
        assert!((t - 316.0).abs() < 0.01);
        assert!((r - 594.0).abs() < 0.01);
        assert!((b - 332.0).abs() < 0.01);
    }

    #[test]
    fn resolve_viewer_display_prefers_active_then_primary_over_window_size() {
        use nsh_core::desktop::{Display, DisplayId};
        use nsh_core::geometry::{Bounds, point, px, size};

        let mut primary = Display::new(
            DisplayId(1),
            Bounds::new(point(px(0.0), px(0.0)), size(px(1536.0), px(864.0))),
            Bounds::new(point(px(0.0), px(0.0)), size(px(1536.0), px(824.0))),
            true,
        );
        primary.scale_factor = 1.25; // 1920x1080 physical

        let mut secondary = Display::new(
            DisplayId(2),
            Bounds::new(point(px(1536.0), px(0.0)), size(px(2560.0), px(1440.0))),
            Bounds::new(point(px(1536.0), px(0.0)), size(px(2560.0), px(1400.0))),
            false,
        );
        secondary.scale_factor = 1.0;

        // Default small window (1160x740) must NOT suppress real monitor size.
        assert_eq!(
            resolve_viewer_physical_display_size(&[primary.clone(), secondary.clone()], None, (1160.0, 740.0), 1.0),
            (1920, 1080)
        );
        assert_eq!(
            resolve_viewer_physical_display_size(&[primary, secondary], Some(DisplayId(2)), (1160.0, 740.0), 1.25),
            (2560, 1440)
        );
        // Empty displays list (mobile/headless) falls back to canvas_bounds * scale_factor.
        assert_eq!(
            resolve_viewer_physical_display_size(&[], None, (1160.0, 740.0), 1.25),
            (1450, 925)
        );
    }

    #[test]
    fn decide_headless_auto_res_warns_at_640x480_and_upgrades_once_modes_appear() {
        let only_640 = [DisplayResolution { width: 640, height: 480 }];
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1920, 1080), &only_640, false, false),
            HeadlessAutoResAction::WarnOnly
        );
        // Repeated DisplayList with same 640x480 must not re-warn.
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1920, 1080), &only_640, false, true),
            HeadlessAutoResAction::None
        );
        // Once host exposes 1080p (e.g. VDD plugged in), auto-switch still fires because
        // `already_switched` was not burned by the earlier 640x480 warning.
        let with_1080 = [
            DisplayResolution { width: 1920, height: 1080 },
            DisplayResolution { width: 640, height: 480 },
        ];
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1920, 1080), &with_1080, false, true),
            HeadlessAutoResAction::Switch(DisplayResolution { width: 1920, height: 1080 })
        );
        // After switching once, subsequent DisplayList updates do not loop.
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1920, 1080), &with_1080, true, true),
            HeadlessAutoResAction::None
        );
        // Non-headless hosts are untouched.
        assert_eq!(
            decide_headless_auto_res(false, (640, 480), (1920, 1080), &with_1080, false, false),
            HeadlessAutoResAction::None
        );
        // 1280x1024 and 1366x768 hosts must not trigger a false low-res warning (De Morgan bug).
        let only_1280x1024 = [DisplayResolution { width: 1280, height: 1024 }];
        assert_eq!(
            decide_headless_auto_res(true, (1280, 1024), (1920, 1080), &only_1280x1024, false, false),
            HeadlessAutoResAction::None
        );
        let only_1366 = [DisplayResolution { width: 1366, height: 768 }];
        assert_eq!(
            decide_headless_auto_res(true, (1366, 768), (1920, 1080), &only_1366, false, false),
            HeadlessAutoResAction::None
        );
        // 1366x768 laptops and portrait phones (1080x2400) should still upgrade/warn at 640x480.
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1366, 768), &with_1080, false, false),
            HeadlessAutoResAction::Switch(DisplayResolution { width: 1920, height: 1080 })
        );
        assert_eq!(
            decide_headless_auto_res(true, (640, 480), (1080, 2400), &only_640, false, false),
            HeadlessAutoResAction::WarnOnly
        );
    }
}
