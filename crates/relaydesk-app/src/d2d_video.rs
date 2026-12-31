#![cfg(target_os = "windows")]

//! Native Direct2D video presentation component for Windows.
//!
//! Renders decoded BGRA remote-desktop frames directly onto the window's existing Direct2D /
//! D3D11 device (`ID2D1DeviceContext`) instead of opening a separate `wgpu` device. This avoids
//! non-D3D12 headless OpenGL readback bugs (e.g. Glenfly Arise1020, legacy Intel GPUs, VMs/RDP),
//! removes the ~0.7–1.0 s first-session `wgpu` cold-init stall, and cuts redundant texture copies
//! while staying inline inside NSH's Direct2D paint pass (zero child-HWND airspace issues).

use nsh_platform_windows::windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
    D2D1_PIXEL_FORMAT,
};
use nsh_platform_windows::windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
    ID2D1Bitmap1, ID2D1DeviceContext, ID2D1SolidColorBrush,
};
use nsh_platform_windows::windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use nsh_platform_windows::windows::core::Interface;
use nsh_platform_windows::{ComponentContext, Components, NativeComponent};
use relaydesk_ui::video_renderer::{
    NATIVE_VIDEO_COMPONENT_NAME, VideoFrameHub, VideoFrameSnapshot, VideoViewportRect,
    ViewportParams, compute_cursor_draw_rect, premultiply_bgra,
};
use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::warn;

const CANVAS_BG_COLOR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.043,
    g: 0.059,
    b: 0.090,
    a: 1.0,
};

struct CachedBitmap {
    bitmap: ID2D1Bitmap1,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct DrawCache {
    /// Raw COM pointer identity of the `ID2D1Device` that created our cached resources.
    /// Automatically invalidates and recreates bitmaps/brushes after Windows GPU device loss/TDR.
    device_ptr: usize,
    bg_brush: Option<ID2D1SolidColorBrush>,
    video: Option<CachedBitmap>,
    cursor: Option<CachedBitmap>,
    cursor_meta: (u32, u32, u32, u32),
    uploaded_frame_gen: u64,
    uploaded_cursor_gen: u64,
    cursor_premul_scratch: Vec<u8>,
}

impl DrawCache {
    fn reset_device_resources(&mut self, device_ptr: usize) {
        self.device_ptr = device_ptr;
        self.bg_brush = None;
        self.video = None;
        self.cursor = None;
        self.uploaded_frame_gen = 0;
        self.uploaded_cursor_gen = 0;
    }

    fn reset_session_state(&mut self) {
        self.video = None;
        self.cursor = None;
        self.cursor_meta = (0, 0, 0, 0);
        self.uploaded_frame_gen = 0;
        self.uploaded_cursor_gen = 0;
    }
}

struct Direct2DVideoComponent {
    ctx: ComponentContext,
    hub: Option<Arc<VideoFrameHub>>,
    waker_token: Option<u64>,
    redraw_pending: Arc<AtomicBool>,
    cache: RefCell<DrawCache>,
}

struct BitmapUpload<'a> {
    width: u32,
    height: u32,
    stride: u32,
    pixels: &'a [u8],
    premultiplied_alpha: bool,
}

impl Direct2DVideoComponent {
    fn new(ctx: ComponentContext) -> Self {
        Self {
            ctx,
            hub: None,
            waker_token: None,
            redraw_pending: Arc::new(AtomicBool::new(false)),
            cache: RefCell::new(DrawCache::default()),
        }
    }

    fn detach_hub(&mut self) {
        if let (Some(hub), Some(token)) = (self.hub.take(), self.waker_token.take()) {
            hub.clear_external_waker(token);
        }
        self.redraw_pending.store(false, Ordering::Release);
        self.cache.borrow_mut().reset_session_state();
    }

    fn attach_hub(&mut self, hub_id: u64) {
        self.detach_hub();
        let Some(hub) = VideoFrameHub::lookup(hub_id) else {
            return;
        };
        let ctx = self.ctx.clone();
        let pending = Arc::clone(&self.redraw_pending);
        let token = hub.set_external_waker(Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                ctx.redraw();
            }
        }));
        self.hub = Some(hub);
        self.waker_token = Some(token);
        // Trigger an immediate paint in case the first IDR frame arrived before `set_prop`.
        if !self.redraw_pending.swap(true, Ordering::AcqRel) {
            self.ctx.redraw();
        }
    }

    fn upload_bitmap(
        dc: &ID2D1DeviceContext,
        slot: &mut Option<CachedBitmap>,
        upload: BitmapUpload<'_>,
    ) -> bool {
        let BitmapUpload {
            width,
            height,
            stride,
            pixels,
            premultiplied_alpha,
        } = upload;
        if width == 0 || height == 0 || stride < width.saturating_mul(4) {
            return false;
        }
        let needed = (stride as usize).saturating_mul(height as usize);
        if needed == 0 || pixels.len() < needed {
            return false;
        }

        if let Some(cached) = slot.as_ref()
            && cached.width == width
            && cached.height == height
        {
            match unsafe { cached.bitmap.CopyFromMemory(None, pixels.as_ptr().cast(), stride) } {
                Ok(()) => return true,
                Err(e) => {
                    warn!(width, height, error = %e, "Direct2D video CopyFromMemory failed; recreating bitmap");
                }
            }
        }

        *slot = None;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: if premultiplied_alpha {
                    D2D1_ALPHA_MODE_PREMULTIPLIED
                } else {
                    D2D1_ALPHA_MODE_IGNORE
                },
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        match unsafe {
            dc.CreateBitmap(
                D2D_SIZE_U { width, height },
                Some(pixels.as_ptr().cast()),
                stride,
                &props,
            )
        } {
            Ok(bitmap) => {
                *slot = Some(CachedBitmap {
                    bitmap,
                    width,
                    height,
                });
                true
            }
            Err(e) => {
                warn!(width, height, error = %e, "Direct2D video CreateBitmap failed");
                false
            }
        }
    }
}

impl Drop for Direct2DVideoComponent {
    fn drop(&mut self) {
        self.detach_hub();
    }
}

impl NativeComponent for Direct2DVideoComponent {
    fn set_prop(&mut self, name: &str, value: Option<&serde_json::Value>) {
        if name != "hub_id" {
            return;
        }
        let parsed = value.and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        match parsed {
            Some(id) => self.attach_hub(id),
            None => self.detach_hub(),
        }
    }

    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        // Clear coalescing flag BEFORE snapshotting the hub so any frame pushed concurrently
        // right after this snapshot reliably schedules a follow-up paint.
        self.redraw_pending.store(false, Ordering::Release);

        let (cw, ch) = size;
        if cw <= 0.0 || ch <= 0.0 {
            return;
        }

        let mut cache = self.cache.borrow_mut();

        // Detect D2D device recreation (after TDR / sleep / monitor reset) and drop stale bitmaps.
        let device_ptr = unsafe { dc.GetDevice() }
            .map(|d| d.as_raw() as usize)
            .unwrap_or(0);
        if device_ptr != 0 && device_ptr != cache.device_ptr {
            cache.reset_device_resources(device_ptr);
        }

        // Fill canvas backdrop matching `RemoteVideoRenderer`.
        if cache.bg_brush.is_none() {
            cache.bg_brush = unsafe { dc.CreateSolidColorBrush(&CANVAS_BG_COLOR, None) }.ok();
        }
        if let Some(brush) = cache.bg_brush.as_ref() {
            let full = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: cw,
                bottom: ch,
            };
            unsafe { dc.FillRectangle(&full, brush) };
        }

        let Some(hub) = self.hub.as_ref() else {
            return;
        };
        let Some(VideoFrameSnapshot {
            pending_frame,
            pending_cursor,
            cursor_pos,
            mobile_cursor_dot: _,
            scale_mode,
            zoom,
            pan_x,
            pan_y,
        }) = hub.snapshot_for_render(cache.uploaded_frame_gen, cache.uploaded_cursor_gen)
        else {
            return;
        };

        if let Some((generation, bgra)) = pending_frame
            && bgra.width > 0
            && bgra.height > 0
        {
            let row_bytes = (bgra.width as usize).saturating_mul(4);
            let strided_len = bgra.stride.saturating_mul(bgra.height as usize);
            let tight_len = row_bytes.saturating_mul(bgra.height as usize);
            let uploaded = if bgra.stride >= row_bytes
                && bgra.data.len() >= strided_len
                && let Ok(stride) = u32::try_from(bgra.stride)
            {
                Self::upload_bitmap(
                    dc,
                    &mut cache.video,
                    BitmapUpload {
                        width: bgra.width,
                        height: bgra.height,
                        stride,
                        pixels: &bgra.data[..strided_len],
                        premultiplied_alpha: false,
                    },
                )
            } else if bgra.data.len() >= tight_len
                && let Ok(stride) = u32::try_from(row_bytes)
            {
                Self::upload_bitmap(
                    dc,
                    &mut cache.video,
                    BitmapUpload {
                        width: bgra.width,
                        height: bgra.height,
                        stride,
                        pixels: &bgra.data[..tight_len],
                        premultiplied_alpha: false,
                    },
                )
            } else {
                false
            };
            if uploaded {
                cache.uploaded_frame_gen = generation;
            }
        }

        if let Some((generation, cur)) = pending_cursor {
            let row_bytes = (cur.width as usize).saturating_mul(4);
            let total = row_bytes.saturating_mul(cur.height as usize);
            if cur.width > 0
                && cur.height > 0
                && cur.bgra.len() >= total
                && let Ok(stride) = u32::try_from(row_bytes)
            {
                let mut premul = std::mem::take(&mut cache.cursor_premul_scratch);
                premultiply_bgra(&cur.bgra[..total], &mut premul);
                let uploaded = Self::upload_bitmap(
                    dc,
                    &mut cache.cursor,
                    BitmapUpload {
                        width: cur.width,
                        height: cur.height,
                        stride,
                        pixels: &premul,
                        premultiplied_alpha: true,
                    },
                );
                cache.cursor_premul_scratch = premul;
                if uploaded {
                    cache.cursor_meta = (cur.width, cur.height, cur.hotspot_x, cur.hotspot_y);
                    cache.uploaded_cursor_gen = generation;
                }
            }
        }

        let Some(video) = cache.video.as_ref() else {
            return;
        };

        let mut dpi_x = 96.0f32;
        let mut dpi_y = 96.0f32;
        unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
        let scale = (dpi_x / 96.0).max(0.5);

        let vp = VideoViewportRect::compute(ViewportParams {
            canvas_w: cw,
            canvas_h: ch,
            scale,
            remote_w: video.width,
            remote_h: video.height,
            mode: scale_mode,
            zoom,
            pan_x,
            pan_y,
        });

        let dst = D2D_RECT_F {
            left: vp.x,
            top: vp.y,
            right: vp.x + vp.w,
            bottom: vp.y + vp.h,
        };
        unsafe {
            dc.DrawBitmap(
                &video.bitmap,
                Some(&dst),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
        }

        if cursor_pos.2
            && let Some(cursor) = cache.cursor.as_ref()
            && let Some((left, top, right, bottom)) = compute_cursor_draw_rect(
                vp,
                video.width,
                video.height,
                cache.cursor_meta,
                (cursor_pos.0, cursor_pos.1),
            )
        {
            let cdst = D2D_RECT_F {
                left,
                top,
                right,
                bottom,
            };
            unsafe {
                dc.DrawBitmap(
                    &cursor.bitmap,
                    Some(&cdst),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
        }
    }
}

/// Register RelayDesk's native Direct2D video surface component on NSH Windows `AppOptions`.
pub fn register(components: &Components) {
    components.register(
        NATIVE_VIDEO_COMPONENT_NAME,
        Rc::new(|ctx| Box::new(Direct2DVideoComponent::new(ctx))),
    );
}
