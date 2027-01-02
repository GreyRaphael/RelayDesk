use super::helpers::{
    apply_temp_upload_enqueue, fail_in_flight_transfers_list, remove_temp_upload_async,
    remove_temp_uploads_async, should_pause_stream_for, truncate_terminal_history,
};
use crate::i18n::Tr;
use crate::video_renderer::{ScaleMode, VideoFrameHub};
use nsh_base::{Terminal, TerminalApi};
use nsh_core::prelude::*;
use relaydesk_core::{
    codec::VideoCodec,
    config::UiLanguage,
    file_transfer::default_downloads_dir,
    transport::TransportKind,
    tunnel::TunnelRuleInfo,
    viewer::{QualityPreset, ViewerHandle},
};
use relaydesk_proto::{DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry, SessionMode};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    Closed,
    Split,
    Full,
}

/// Mutually exclusive transient session popovers and mobile bottom sheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPopover {
    ConnInfo,
    Resolution,
    Tunnels,
    MobileMore,
    MobileGestureHelp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransferItem {
    pub id: u64,
    pub name: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub is_upload: bool,
    pub finished: Option<(bool, String)>,
}

/// Per-session remote file browser and transfer queue state.
#[derive(Clone)]
pub struct FilesState {
    pub show_files: Signal<bool>,
    pub remote_path: Signal<String>,
    pub remote_parent: Signal<Option<String>>,
    pub remote_entries: Signal<Vec<FileEntry>>,
    pub files_loading: Signal<bool>,
    pub files_error: Signal<Option<String>>,
    pub transfers: Signal<Vec<TransferItem>>,
    pub conflict_policy: Signal<FileConflictPolicy>,
    pub local_download_dir: Signal<PathBuf>,
    pub show_mkdir: Signal<bool>,
    pub mkdir_text: Signal<String>,
    pub action_menu_entry: Signal<Option<FileEntry>>,
    pub renaming_path: Signal<Option<String>>,
    pub rename_text: Signal<String>,
    pub staged_temp_uploads: Rc<RefCell<HashMap<String, VecDeque<PathBuf>>>>,
}

/// Per-session remote PTY terminal state.
#[derive(Clone)]
pub struct TerminalState {
    pub terminal_mode: Signal<TerminalMode>,
    pub term_id: Signal<u32>,
    pub term_ref: ComponentRef<Terminal>,
    pub term_open_sent: Signal<bool>,
    pub term_exit_msg: Signal<Option<String>>,
    pub term_cols: Signal<u16>,
    pub term_rows: Signal<u16>,
    pub term_pending: Rc<RefCell<Vec<Vec<u8>>>>,
    pub term_history: Rc<RefCell<Vec<u8>>>,
}

/// Per-session mobile Mouse Mode, overlays, and latched modifier state.
#[derive(Clone)]
pub struct MobileState {
    pub mobile_input_active: Signal<bool>,
    pub mobile_keys_fn: Signal<bool>,
    pub mobile_show_virtual_mouse: Signal<bool>,
    pub mobile_show_lr_buttons: Signal<bool>,
    pub mobile_toolbar_expanded: Signal<bool>,
    pub mobile_wheel_offset_y: Signal<f32>,
    pub virtual_ctrl: Signal<bool>,
    pub virtual_alt: Signal<bool>,
    pub virtual_shift: Signal<bool>,
    pub virtual_meta: Signal<bool>,
}

/// Active remote viewer session state (one tab per connected device).
type MouseUpHook = Rc<dyn Fn(MouseButton)>;

#[derive(Clone)]
pub struct SessionTab {
    pub owner: Owner,
    pub id: u64,
    pub target_key: String,
    pub mode: SessionMode,
    pub title: Signal<String>,
    pub remote_os: Signal<String>,
    pub handle: ViewerHandle,
    pub video_hub: Arc<VideoFrameHub>,

    // Telemetry & connection status
    pub connected: Signal<bool>,
    pub transport: Signal<Option<TransportKind>>,
    pub video_codec: Signal<Option<VideoCodec>>,
    pub codec_fallback_reason: Signal<Option<String>>,
    pub decoder_backend: Signal<String>,
    pub remote_size: Signal<(u32, u32)>,
    pub fps: Signal<f32>,
    pub rtt_ms: Signal<u64>,
    pub kbps: Signal<u32>,
    pub reconnecting: Signal<Option<(u32, u64, String)>>,
    pub disconnected: Signal<Option<String>>,
    pub notice: Signal<Option<String>>,

    // Displays & resolutions
    pub displays: Signal<Vec<DisplayInfo>>,
    pub active_display: Signal<u32>,
    pub modes: Signal<Vec<DisplayResolution>>,
    pub is_headless: Signal<bool>,
    pub initial_res: Signal<Option<(u32, u32)>>,
    pub auto_res_tried: Signal<bool>,

    // Toolbar & panel visibility
    pub scale_mode: Signal<ScaleMode>,
    pub quality_preset: Signal<QualityPreset>,
    pub active_popover: Signal<Option<SessionPopover>>,
    pub show_shortcuts: Signal<bool>,
    pub toolbar_collapsed: Signal<bool>,
    pub fullscreen: Signal<bool>,
    pub key_grab_enabled: Signal<bool>,
    pub stream_paused_sent: Rc<Cell<bool>>,

    // Shared viewport & pointer state
    pub zoom: Signal<f32>,
    pub pan_x: Signal<f32>,
    pub pan_y: Signal<f32>,
    pub canvas_bounds: Signal<(f32, f32)>,
    pub has_remote_cursor: Signal<bool>,
    pub last_local_mouse_at: Rc<Cell<Option<Instant>>>,
    pub desktop_mouse_up_hook: Rc<RefCell<Option<MouseUpHook>>>,
    pub closing: Arc<AtomicBool>,

    // Cohesive subsystem state
    pub files: FilesState,
    pub term: TerminalState,
    pub mobile: MobileState,

    // TCP Tunnels state
    pub tunnels: Signal<Vec<TunnelRuleInfo>>,
    pub tunnel_local_port: Signal<String>,
    pub tunnel_target_host: Signal<String>,
    pub tunnel_target_port: Signal<String>,
}

impl PartialEq for SessionTab {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl SessionTab {
    /// Allocate a new session tab inside the currently active reactive `Owner`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        id: u64,
        target_key: String,
        mode: SessionMode,
        title: String,
        remote_os: String,
        handle: ViewerHandle,
        video_hub: Arc<VideoFrameHub>,
        initial_quality: QualityPreset,
    ) -> Self {
        Self {
            owner: Owner::current(),
            id,
            target_key,
            mode,
            title: signal(title),
            remote_os: signal(remote_os),
            handle,
            video_hub,
            connected: signal(false),
            transport: signal(None),
            video_codec: signal(None),
            codec_fallback_reason: signal(None),
            decoder_backend: signal(String::new()),
            remote_size: signal((0, 0)),
            fps: signal(0.0),
            rtt_ms: signal(0),
            kbps: signal(0),
            reconnecting: signal(None),
            disconnected: signal(None),
            notice: signal(None),
            displays: signal(Vec::new()),
            active_display: signal(0),
            modes: signal(Vec::new()),
            is_headless: signal(false),
            initial_res: signal(None),
            auto_res_tried: signal(false),
            scale_mode: signal(ScaleMode::Fit),
            quality_preset: signal(initial_quality),
            active_popover: signal(None),
            show_shortcuts: signal(false),
            toolbar_collapsed: signal(false),
            fullscreen: signal(false),
            key_grab_enabled: signal(mode == SessionMode::Desktop),
            stream_paused_sent: Rc::new(Cell::new(false)),
            zoom: signal(1.0),
            pan_x: signal(0.0),
            pan_y: signal(0.0),
            canvas_bounds: signal((1280.0, 720.0)),
            has_remote_cursor: signal(false),
            last_local_mouse_at: Rc::new(Cell::new(None)),
            desktop_mouse_up_hook: Rc::new(RefCell::new(None)),
            closing: Arc::new(AtomicBool::new(false)),
            files: FilesState {
                show_files: signal(mode == SessionMode::FileTransfer),
                remote_path: signal(String::new()),
                remote_parent: signal(None),
                remote_entries: signal(Vec::new()),
                files_loading: signal(false),
                files_error: signal(None),
                transfers: signal(Vec::new()),
                conflict_policy: signal(FileConflictPolicy::Rename),
                local_download_dir: signal(default_downloads_dir()),
                show_mkdir: signal(false),
                mkdir_text: signal(String::new()),
                action_menu_entry: signal(None),
                renaming_path: signal(None),
                rename_text: signal(String::new()),
                staged_temp_uploads: Rc::new(RefCell::new(HashMap::new())),
            },
            term: TerminalState {
                terminal_mode: signal(if mode == SessionMode::Terminal {
                    TerminalMode::Full
                } else {
                    TerminalMode::Closed
                }),
                term_id: signal(0),
                term_ref: component_ref(),
                term_open_sent: signal(false),
                term_exit_msg: signal(None),
                term_cols: signal(if crate::theme::is_mobile() { 48 } else { 100 }),
                term_rows: signal(24),
                term_pending: Rc::new(RefCell::new(Vec::new())),
                term_history: Rc::new(RefCell::new(Vec::new())),
            },
            mobile: MobileState {
                mobile_input_active: signal(false),
                mobile_keys_fn: signal(false),
                mobile_show_virtual_mouse: signal(true),
                mobile_show_lr_buttons: signal(false),
                mobile_toolbar_expanded: signal(true),
                mobile_wheel_offset_y: signal(0.0),
                virtual_ctrl: signal(false),
                virtual_alt: signal(false),
                virtual_shift: signal(false),
                virtual_meta: signal(false),
            },
            tunnels: signal(Vec::new()),
            tunnel_local_port: signal("18080".to_string()),
            tunnel_target_host: signal("127.0.0.1".to_string()),
            tunnel_target_port: signal("8080".to_string()),
        }
    }

    pub fn open_or_restart_terminal(&self, cols: u16, rows: u16) {
        let prev = self.term.term_id.get_untracked();
        if prev > 0 && self.term.term_open_sent.get_untracked() {
            self.handle.close_terminal(prev);
        }
        let next_id = prev.saturating_add(1).max(1);
        self.term.term_id.set(next_id);
        self.term.term_open_sent.set(true);
        self.term.term_exit_msg.set(None);
        self.term.term_pending.borrow_mut().clear();
        self.term.term_history.borrow_mut().clear();
        if let Some(api) = self.term.term_ref.api::<TerminalApi>() {
            api.reset();
        }
        let c = cols.clamp(20, 400);
        let r = rows.clamp(6, 200);
        self.handle.open_terminal(next_id, c, r);
    }

    pub fn set_terminal_mode(&self, next: TerminalMode) {
        let prev = self.term.terminal_mode.get_untracked();
        if prev == next {
            return;
        }
        self.term.terminal_mode.set(next);
        let cols = self.term.term_cols.get_untracked();
        let rows = self.term.term_rows.get_untracked();
        match next {
            TerminalMode::Closed => {
                // Leave `stream_paused_sent` untouched so `lib.rs`'s reactive `sync_stream_paused`
                // effect observes `true -> false` and actually resumes streaming on active tabs
                // while keeping background keepalive tabs paused.
            }
            TerminalMode::Split => {
                if self.connected.get_untracked() && !self.term.term_open_sent.get_untracked() {
                    self.open_or_restart_terminal(cols, rows);
                }
            }
            TerminalMode::Full => {
                self.stream_paused_sent.set(true);
                self.handle.set_stream_paused(true);
                if self.connected.get_untracked() && !self.term.term_open_sent.get_untracked() {
                    self.open_or_restart_terminal(cols, rows);
                }
            }
        }
    }

    pub fn should_pause_stream(&self, active_tab_id: Option<u64>) -> bool {
        if self.mode != SessionMode::Desktop {
            return false;
        }
        should_pause_stream_for(active_tab_id, self.id, self.term.terminal_mode.get_untracked())
    }

    pub fn sync_stream_paused(&self, active_tab_id: Option<u64>) {
        if self.mode != SessionMode::Desktop {
            return;
        }
        let pause = self.should_pause_stream(active_tab_id);
        if self.stream_paused_sent.replace(pause) != pause {
            self.handle.set_stream_paused(pause);
        }
    }

    /// Replay buffered PTY history into a freshly mounted [`Terminal`] widget and drain
    /// `term_pending`. Returns `true` once `term_ref` is bound.
    pub fn hydrate_mounted_terminal(&self) -> bool {
        let Some(api) = self.term.term_ref.api::<TerminalApi>() else {
            return false;
        };
        self.term.term_pending.borrow_mut().clear();
        let history = self.term.term_history.borrow().clone();
        if !history.is_empty() {
            // Reset first so output that arrived between mount and hydration is never duplicated.
            api.reset();
            api.write_bytes(&history);
        }
        true
    }

    pub fn focus_terminal(&self) {
        if let Some(api) = self.term.term_ref.api::<TerminalApi>() {
            api.focus();
        }
    }

    pub fn clear_terminal_input(&self) {
        if let Some(api) = self.term.term_ref.api::<TerminalApi>() {
            api.clear_input();
        }
    }

    pub fn push_terminal_output(&self, data: Vec<u8>) {
        const MAX_TERM_HISTORY: usize = 64 * 1024;
        {
            let mut hist = self.term.term_history.borrow_mut();
            hist.extend_from_slice(&data);
            truncate_terminal_history(&mut hist, MAX_TERM_HISTORY);
        }
        if let Some(api) = self.term.term_ref.api::<TerminalApi>() {
            let pending: Vec<Vec<u8>> = self.term.term_pending.borrow_mut().drain(..).collect();
            for chunk in pending {
                api.write_bytes(&chunk);
            }
            api.write_bytes(&data);
        } else {
            let mut pend = self.term.term_pending.borrow_mut();
            pend.push(data);
            if pend.len() > 256 {
                let drop_n = pend.len() - 256;
                pend.drain(..drop_n);
            }
        }
    }

    /// Record `path` ONLY when `upload_path` succeeded (`enqueued == true`). When `false`,
    /// delete `path` directly instead of calling `take_and_remove_temp_upload` (`pop_front`),
    /// which would delete an unrelated in-flight upload sharing the same filename.
    pub fn register_temp_upload_if_enqueued(
        &self,
        enqueued: bool,
        remote_name: String,
        path: PathBuf,
    ) {
        let closing = self.closing.load(Ordering::Acquire);
        let mut map = self.files.staged_temp_uploads.borrow_mut();
        apply_temp_upload_enqueue(
            &mut map,
            closing,
            enqueued,
            remote_name,
            path,
            remove_temp_upload_async,
        );
    }

    pub fn take_and_remove_temp_upload(&self, remote_name: &str) {
        let popped = {
            let mut map = self.files.staged_temp_uploads.borrow_mut();
            if let Some(q) = map.get_mut(remote_name) {
                let p = q.pop_front();
                if q.is_empty() {
                    map.remove(remote_name);
                }
                p
            } else {
                None
            }
        };
        if let Some(path) = popped {
            remove_temp_upload_async(path);
        }
    }

    pub fn cleanup_all_temp_uploads(&self) {
        let paths: Vec<PathBuf> = self
            .files.staged_temp_uploads
            .borrow_mut()
            .drain()
            .flat_map(|(_, q)| q)
            .collect();
        if !paths.is_empty() {
            remove_temp_uploads_async(paths);
        }
    }

    /// Clean all staged temp uploads and mark any in-flight transfers failed when the viewer
    /// drops its `FileTransferEngine` on reconnect or disconnect without sending `TransferFinished`.
    pub fn handle_reconnect_transfers(&self, reason: &str, lang: UiLanguage) {
        self.cleanup_all_temp_uploads();
        let tr = Tr(lang);
        let detail = if reason.trim().is_empty() {
            tr.pick("连接已中断", "Connection lost").to_string()
        } else if tr.is_zh() {
            format!("连接已中断 ({reason})")
        } else {
            format!("Connection lost ({reason})")
        };
        self.files.transfers.update(|list| {
            fail_in_flight_transfers_list(list, &detail);
        });
    }

    pub fn close_and_disconnect(&self) {
        self.closing.store(true, Ordering::Release);
        if self.term.term_open_sent.get_untracked() {
            let tid = self.term.term_id.get_untracked();
            if tid > 0 {
                self.handle.close_terminal(tid);
            }
            self.term.term_open_sent.set(false);
        }
        self.cleanup_all_temp_uploads();
        self.handle.disconnect();
    }

    pub fn popover_is(&self, kind: SessionPopover) -> bool {
        self.active_popover.get() == Some(kind)
    }

    pub fn toggle_popover(&self, kind: SessionPopover) -> bool {
        let opening = self.active_popover.get_untracked() != Some(kind);
        self.active_popover.set(opening.then_some(kind));
        opening
    }

    pub fn close_popover(&self, kind: SessionPopover) {
        if self.active_popover.get_untracked() == Some(kind) {
            self.active_popover.set(None);
        }
    }

    /// Close any mutually exclusive transient popover or mobile bottom sheet without
    /// altering `show_files`, `renaming_path`, or `terminal_mode`.
    pub fn clear_transient_overlays(&self) {
        self.active_popover.set(None);
    }

    pub fn sync_video_transform(&self) {
        self.video_hub.set_view_transform(
            self.scale_mode.get_untracked(),
            self.zoom.get_untracked(),
            self.pan_x.get_untracked(),
            self.pan_y.get_untracked(),
        );
    }

    /// Re-clamp `(pan_x, pan_y)` after the remote frame dimensions change (e.g. display switch
    /// or resolution change) so stored pan signals never retain stale out-of-bounds dead zones.
    pub fn clamp_pan_for_remote_size(&self, rw: u32, rh: u32) {
        if rw == 0 || rh == 0 {
            return;
        }
        let (cw, ch) = self.canvas_bounds.get_untracked();
        let px_cur = self.pan_x.get_untracked();
        let py_cur = self.pan_y.get_untracked();
        let (cx, cy) = crate::video_renderer::VideoViewportRect::clamp_pan(
            crate::video_renderer::ViewportParams {
                canvas_w: cw,
                canvas_h: ch,
                scale: pixel_ratio().max(1.0),
                remote_w: rw,
                remote_h: rh,
                mode: self.scale_mode.get_untracked(),
                zoom: self.zoom.get_untracked(),
                pan_x: px_cur,
                pan_y: py_cur,
            },
        );
        if (cx - px_cur).abs() > 0.5 || (cy - py_cur).abs() > 0.5 {
            self.pan_x.set(cx);
            self.pan_y.set(cy);
            self.sync_video_transform();
        }
    }

    pub fn active_transfer_count(&self) -> usize {
        self.files.transfers
            .get()
            .iter()
            .filter(|t| t.finished.is_none())
            .count()
    }

    /// True when any desktop overlay/drawer/popover, terminal Full, or disconnected/reconnecting
    /// state covers or interrupts the canvas.
    pub fn has_desktop_blocking_overlay(&self, settings_open: bool) -> bool {
        settings_open
            || self.files.show_files.get()
            || matches!(
                self.active_popover.get(),
                Some(
                    SessionPopover::Tunnels
                        | SessionPopover::Resolution
                        | SessionPopover::ConnInfo
                )
            )
            || self.term.terminal_mode.get() == TerminalMode::Full
            || !self.connected.get()
            || self.reconnecting.get().is_some()
            || self.disconnected.get().is_some()
    }

    pub fn has_desktop_blocking_overlay_untracked(&self, settings_open: bool) -> bool {
        settings_open
            || self.files.show_files.get_untracked()
            || matches!(
                self.active_popover.get_untracked(),
                Some(
                    SessionPopover::Tunnels
                        | SessionPopover::Resolution
                        | SessionPopover::ConnInfo
                )
            )
            || self.term.terminal_mode.get_untracked() == TerminalMode::Full
            || !self.connected.get_untracked()
            || self.reconnecting.get_untracked().is_some()
            || self.disconnected.get_untracked().is_some()
    }

    /// True when the OS low-level `key_grab` hook should stay armed for this tab.
    pub fn is_desktop_key_grab_eligible(&self, settings_open: bool, window_focused: bool) -> bool {
        self.mode == SessionMode::Desktop
            && window_focused
            && self.key_grab_enabled.get()
            && !self.has_desktop_blocking_overlay(settings_open)
    }

    /// True when the desktop video canvas may automatically grab keyboard focus (also excludes Split terminal).
    pub fn is_desktop_canvas_focus_eligible_untracked(&self, settings_open: bool) -> bool {
        self.mode == SessionMode::Desktop
            && !self.has_desktop_blocking_overlay_untracked(settings_open)
            && self.term.terminal_mode.get_untracked() == TerminalMode::Closed
    }

    /// Forward an in-window mouse-up event to this tab's `DesktopInputState` so drags released
    /// over toolbars, popovers, drawers, or tabs never stick down remotely.
    pub fn release_desktop_mouse_button(&self, btn: MouseButton) {
        let cb = self.desktop_mouse_up_hook.borrow().clone();
        if let Some(f) = cb {
            f(btn);
        }
    }
}

