use crate::frame::VideoCodec;
use crate::key::UnifiedKeyCode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayResolution {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FileConflictPolicy {
    /// Keep both files by appending `(1)`, `(2)`, etc.
    #[default]
    Rename,
    /// Overwrite the existing file at the destination path.
    Overwrite,
    /// Skip transferring if a file already exists at the destination path.
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileTransferPurpose {
    /// Save directly into the requested destination directory.
    DirectSave,
    /// Stage into a temporary clipboard folder and publish onto the remote OS file clipboard.
    ClipboardStage { batch_id: u64, batch_total: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    SessionHello {
        protocol_version: u8,
        width: u32,
        height: u32,
        hostname: String,
        os: String,
        /// Ordered video codecs supported by the sender (empty defaults to H.264 only).
        supported_codecs: Vec<VideoCodec>,
    },
    /// Normalized screen coordinates in [0.0, 1.0].
    MouseMove {
        x_norm: f32,
        y_norm: f32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// Scroll delta in logical scroll lines/notches (positive dy = scroll up).
    MouseWheel {
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        code: UnifiedKeyCode,
        down: bool,
    },
    /// Unicode text commit (e.g. for Chinese/CJK IME or composed characters).
    TextInput {
        text: String,
    },
    ClipboardText {
        text: String,
    },
    /// Trigger Windows Secure Attention Sequence (Ctrl+Alt+Del) to unlock lock screen.
    SendCtrlAltDel,
    RequestKeyframe,
    SetQuality {
        bitrate_bps: u32,
        max_fps: u8,
    },
    Ping(u64),
    Pong(u64),
    /// Remote hardware cursor shape (tightly-packed BGRA pixels + hotspot).
    CursorShape {
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        bgra: Vec<u8>,
    },
    /// Remote hardware cursor position normalized to the active display `[0.0, 1.0]`.
    CursorPos {
        x_norm: f32,
        y_norm: f32,
        visible: bool,
    },
    /// Advertise available monitors, active display index, supported resolutions, and headless state.
    DisplayList {
        displays: Vec<DisplayInfo>,
        active_index: u32,
        modes: Vec<DisplayResolution>,
        is_headless: bool,
    },
    /// Switch active capture & input display on the host (also refreshes display/mode info).
    SelectDisplay {
        index: u32,
    },
    /// Request changing the host's active display resolution.
    SetResolution {
        width: u32,
        height: u32,
    },
    /// Host response reporting the outcome of a `SetResolution` request.
    ResolutionChanged {
        ok: bool,
        width: u32,
        height: u32,
        error: Option<String>,
    },
    /// Synchronize clipboard image encoded as PNG.
    ClipboardImage {
        png: Vec<u8>,
    },
    /// Browse a remote directory (`""` selects default home/drives).
    FileListRequest {
        path: String,
    },
    FileListResponse {
        path: String,
        parent: Option<String>,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    /// Request the remote peer to start sending a file with `transfer_id`.
    FileDownloadRequest {
        remote_path: String,
        transfer_id: u64,
        conflict: FileConflictPolicy,
    },
    FileMkdirRequest {
        path: String,
    },
    FileRenameRequest {
        old_path: String,
        new_path: String,
    },
    FileDeleteRequest {
        path: String,
    },
    /// Chunked bidirectional file transfer messages (used for both file manager & clipboard files).
    FileTransferStart {
        id: u64,
        /// Filename or safe relative subpath (`dir/sub/file.txt`) inside `dest_dir`.
        name: String,
        total_bytes: u64,
        dest_dir: String,
        purpose: FileTransferPurpose,
        conflict: FileConflictPolicy,
    },
    FileTransferChunk {
        id: u64,
        offset: u64,
        data: Vec<u8>,
    },
    FileTransferAck {
        id: u64,
        next_offset: u64,
    },
    FileTransferFinish {
        id: u64,
        ok: bool,
        error: Option<String>,
    },
    FileTransferCancel {
        id: u64,
    },
    /// Pause/resume host video capture & streaming when a viewer tab is hidden or minimized to tray.
    SetStreamPaused {
        paused: bool,
    },
    /// Open a native remote PTY terminal session on the host.
    TerminalOpen {
        id: u32,
        cols: u16,
        rows: u16,
    },
    /// Send raw keyboard/UTF-8 bytes into a remote PTY terminal.
    TerminalInput {
        id: u32,
        data: Vec<u8>,
    },
    /// Resize an active remote PTY terminal.
    TerminalResize {
        id: u32,
        cols: u16,
        rows: u16,
    },
    /// Close a remote PTY terminal session.
    TerminalClose {
        id: u32,
    },
    /// Raw stdout/stderr VT100 stream from a remote PTY terminal.
    TerminalOutput {
        id: u32,
        data: Vec<u8>,
    },
    /// Notification that a remote PTY terminal exited or failed to start.
    TerminalClosed {
        id: u32,
        exit_code: Option<i32>,
        error: Option<String>,
    },
    /// Open a forwarded TCP stream from the host to `target_host:target_port`.
    TunnelOpen {
        stream_id: u32,
        target_host: String,
        target_port: u16,
    },
    /// Host reply indicating whether the outbound TCP tunnel connected.
    TunnelOpened {
        stream_id: u32,
        ok: bool,
        error: Option<String>,
    },
    /// Bidirectional multiplexed TCP tunnel payload.
    TunnelData {
        stream_id: u32,
        data: Vec<u8>,
    },
    /// Close a multiplexed TCP tunnel stream.
    TunnelClose {
        stream_id: u32,
    },
    /// Execute an atomic keyboard shortcut combination (e.g. Win, Alt+Tab, Win+D/E/R/L, Ctrl+Shift+Esc).
    /// Allows platform backends (notably Windows) to inject chords atomically and use OS-native
    /// shell/lock APIs where synthetic `SendInput` is blocked by Windows security boundaries.
    SendKeyCombo {
        keys: Vec<UnifiedKeyCode>,
    },
    /// Human-readable status or error notice sent from host to viewer (e.g. SAS requires service).
    HostNotice {
        message: String,
    },
    /// Request the host to switch active video codec mid-session (e.g. H.265 decode fallback to H.264).
    SwitchVideoCodec {
        codec: VideoCodec,
    },
}
