use crate::control::ControlMsg;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u8 = 3;
pub const FRAME_HEADER_LEN: usize = 5;
pub const VIDEO_SUBHEADER_LEN: usize = 17; // width(4) + height(4) + flags(1) + ts_ms(8)
pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024 * 1024;

pub const VIDEO_FLAG_KEYFRAME: u8 = 0x01;
pub const VIDEO_FLAG_HEVC: u8 = 0x02;

/// Video compression standard carried inside [`VideoFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}

impl VideoCodec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
        }
    }
}

/// Fast zero-copy check on an encoded binary wire frame (`[type:1][len:4][w:4][h:4][flags:1]...`)
/// used by the relay server to perform H.264 IDR-aware queue eviction without decoding video.
pub fn is_encoded_video_keyframe(raw: &[u8]) -> bool {
    raw.len() >= FRAME_HEADER_LEN + VIDEO_SUBHEADER_LEN
        && raw[0] == FrameType::Video as u8
        && (raw[FRAME_HEADER_LEN + 8] & VIDEO_FLAG_KEYFRAME) != 0
}

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("frame too short: expected at least {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },

    #[error("unknown frame type: 0x{0:02x}")]
    UnknownFrameType(u8),

    #[error("frame payload too large: {0} bytes (max {MAX_FRAME_PAYLOAD})")]
    PayloadTooLarge(usize),

    #[error("control message codec error: {0}")]
    Postcard(#[from] postcard::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Video = 1,
    Control = 2,
}

impl TryFrom<u8> for FrameType {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Video),
            2 => Ok(Self::Control),
            other => Err(ProtoError::UnknownFrameType(other)),
        }
    }
}

/// Encoded H.264 / H.265 video frame (Annex-B byte stream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub timestamp_ms: u64,
    pub data: Bytes,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WireFrame {
    Video(VideoFrame),
    Control(ControlMsg),
}

impl WireFrame {
    /// Encode with a 5-byte `[type: u8][payload_len: u32_be]` framing header.
    /// Suitable for both binary WebSocket messages and raw TCP streams.
    pub fn encode_bytes(&self) -> Result<Bytes, ProtoError> {
        match self {
            Self::Video(v) => {
                let payload_len = VIDEO_SUBHEADER_LEN + v.data.len();
                if payload_len > MAX_FRAME_PAYLOAD {
                    return Err(ProtoError::PayloadTooLarge(payload_len));
                }
                let mut buf = BytesMut::with_capacity(FRAME_HEADER_LEN + payload_len);
                buf.put_u8(FrameType::Video as u8);
                buf.put_u32(payload_len as u32);
                buf.put_u32(v.width);
                buf.put_u32(v.height);
                let mut flags = 0u8;
                if v.keyframe {
                    flags |= VIDEO_FLAG_KEYFRAME;
                }
                if v.codec == VideoCodec::H265 {
                    flags |= VIDEO_FLAG_HEVC;
                }
                buf.put_u8(flags);
                buf.put_u64(v.timestamp_ms);
                buf.extend_from_slice(&v.data);
                Ok(buf.freeze())
            }
            Self::Control(msg) => {
                let payload = postcard::to_allocvec(msg)?;
                if payload.len() > MAX_FRAME_PAYLOAD {
                    return Err(ProtoError::PayloadTooLarge(payload.len()));
                }
                let mut buf = BytesMut::with_capacity(FRAME_HEADER_LEN + payload.len());
                buf.put_u8(FrameType::Control as u8);
                buf.put_u32(payload.len() as u32);
                buf.extend_from_slice(&payload);
                Ok(buf.freeze())
            }
        }
    }

    /// Decode a complete framed buffer `[type: u8][len: u32_be][payload]`.
    pub fn decode_bytes(mut raw: Bytes) -> Result<Self, ProtoError> {
        if raw.len() < FRAME_HEADER_LEN {
            return Err(ProtoError::Truncated {
                expected: FRAME_HEADER_LEN,
                actual: raw.len(),
            });
        }
        let frame_type = FrameType::try_from(raw.get_u8())?;
        let payload_len = raw.get_u32() as usize;
        if payload_len > MAX_FRAME_PAYLOAD {
            return Err(ProtoError::PayloadTooLarge(payload_len));
        }
        if raw.len() < payload_len {
            return Err(ProtoError::Truncated {
                expected: payload_len,
                actual: raw.len(),
            });
        }
        let payload = raw.split_to(payload_len);
        Self::decode_payload(frame_type, payload)
    }

    /// Decode a payload whose 5-byte header has already been parsed (e.g. from a TCP reader).
    pub fn decode_payload(frame_type: FrameType, mut payload: Bytes) -> Result<Self, ProtoError> {
        match frame_type {
            FrameType::Video => {
                if payload.len() < VIDEO_SUBHEADER_LEN {
                    return Err(ProtoError::Truncated {
                        expected: VIDEO_SUBHEADER_LEN,
                        actual: payload.len(),
                    });
                }
                let width = payload.get_u32();
                let height = payload.get_u32();
                let flags = payload.get_u8();
                let timestamp_ms = payload.get_u64();
                Ok(Self::Video(VideoFrame {
                    codec: if (flags & VIDEO_FLAG_HEVC) != 0 {
                        VideoCodec::H265
                    } else {
                        VideoCodec::H264
                    },
                    width,
                    height,
                    keyframe: (flags & VIDEO_FLAG_KEYFRAME) != 0,
                    timestamp_ms,
                    data: payload,
                }))
            }
            FrameType::Control => {
                let msg: ControlMsg = postcard::from_bytes(&payload)?;
                Ok(Self::Control(msg))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{
        DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry, FileTransferPurpose,
        MouseButton,
    };
    use crate::key::UnifiedKeyCode;

    #[test]
    fn roundtrip_video_frame() {
        let frame = WireFrame::Video(VideoFrame {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            keyframe: true,
            timestamp_ms: 42_123,
            data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42]),
        });
        let encoded = frame.encode_bytes().unwrap();
        assert_eq!(encoded[0], FrameType::Video as u8);
        assert!(is_encoded_video_keyframe(&encoded));
        let decoded = WireFrame::decode_bytes(encoded).unwrap();
        assert_eq!(decoded, frame);

        let hevc_frame = WireFrame::Video(VideoFrame {
            codec: VideoCodec::H265,
            width: 2560,
            height: 1440,
            keyframe: true,
            timestamp_ms: 42_140,
            data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01]),
        });
        let hevc_encoded = hevc_frame.encode_bytes().unwrap();
        assert!(is_encoded_video_keyframe(&hevc_encoded));
        assert_eq!(WireFrame::decode_bytes(hevc_encoded).unwrap(), hevc_frame);

        let p_frame = WireFrame::Video(VideoFrame {
            codec: VideoCodec::H265,
            width: 1920,
            height: 1080,
            keyframe: false,
            timestamp_ms: 42_156,
            data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x01]),
        });
        assert!(!is_encoded_video_keyframe(&p_frame.encode_bytes().unwrap()));
        assert!(!is_encoded_video_keyframe(&[1, 0, 0]));
    }

    #[test]
    fn roundtrip_control_messages() {
        assert_eq!(PROTOCOL_VERSION, 3);
        let samples = vec![
            ControlMsg::SessionHello {
                protocol_version: PROTOCOL_VERSION,
                width: 2560,
                height: 1440,
                hostname: "work-win10".to_string(),
                os: "windows".to_string(),
                supported_codecs: vec![VideoCodec::H265, VideoCodec::H264],
            },
            ControlMsg::SwitchVideoCodec {
                codec: VideoCodec::H264,
            },
            ControlMsg::MouseMove {
                x_norm: 0.5,
                y_norm: 0.25,
            },
            ControlMsg::MouseButton {
                button: MouseButton::Left,
                down: true,
            },
            ControlMsg::MouseWheel {
                dx: -1.5,
                dy: 3.0,
            },
            ControlMsg::KeyEvent {
                code: UnifiedKeyCode::Enter,
                down: true,
            },
            ControlMsg::TextInput {
                text: "你好世界!".to_string(),
            },
            ControlMsg::ClipboardText {
                text: "hello 远程桌面".to_string(),
            },
            ControlMsg::SendCtrlAltDel,
            ControlMsg::RequestKeyframe,
            ControlMsg::SetQuality {
                bitrate_bps: 4_000_000,
                max_fps: 60,
            },
            ControlMsg::Ping(1_700_000_001),
            ControlMsg::Pong(1_700_000_001),
            ControlMsg::CursorShape {
                width: 16,
                height: 16,
                hotspot_x: 1,
                hotspot_y: 2,
                bgra: vec![255; 16 * 16 * 4],
            },
            ControlMsg::CursorPos {
                x_norm: 0.3,
                y_norm: 0.7,
                visible: true,
            },
            ControlMsg::DisplayList {
                displays: vec![
                    DisplayInfo {
                        index: 0,
                        name: "Display 1".into(),
                        width: 1920,
                        height: 1080,
                        x: 0,
                        y: 0,
                        primary: true,
                    },
                    DisplayInfo {
                        index: 1,
                        name: "Display 2".into(),
                        width: 2560,
                        height: 1440,
                        x: 1920,
                        y: 0,
                        primary: false,
                    },
                ],
                active_index: 0,
                modes: vec![
                    DisplayResolution {
                        width: 2560,
                        height: 1440,
                    },
                    DisplayResolution {
                        width: 1920,
                        height: 1080,
                    },
                ],
                is_headless: false,
            },
            ControlMsg::SelectDisplay { index: 1 },
            ControlMsg::SetResolution {
                width: 2560,
                height: 1440,
            },
            ControlMsg::ResolutionChanged {
                ok: true,
                width: 2560,
                height: 1440,
                error: None,
            },
            ControlMsg::ClipboardImage {
                png: vec![0x89, b'P', b'N', b'G'],
            },
            ControlMsg::FileListRequest {
                path: "/home/gewei".into(),
            },
            ControlMsg::FileListResponse {
                path: "/home/gewei".into(),
                parent: Some("/home".into()),
                entries: vec![FileEntry {
                    name: "report.pdf".into(),
                    path: "/home/gewei/report.pdf".into(),
                    is_dir: false,
                    size: 12345,
                    modified_unix: 1_700_000_000,
                }],
                error: None,
            },
            ControlMsg::FileDownloadRequest {
                remote_path: "/home/gewei/report.pdf".into(),
                transfer_id: 7,
                conflict: FileConflictPolicy::Overwrite,
            },
            ControlMsg::FileDownloadRequest {
                remote_path: "/home/gewei/skip.pdf".into(),
                transfer_id: 8,
                conflict: FileConflictPolicy::Skip,
            },
            ControlMsg::FileDownloadRequest {
                remote_path: "/home/gewei/rename.pdf".into(),
                transfer_id: 9,
                conflict: FileConflictPolicy::Rename,
            },
            ControlMsg::FileMkdirRequest {
                path: "/home/gewei/new_dir".into(),
            },
            ControlMsg::FileRenameRequest {
                old_path: "/home/gewei/a.txt".into(),
                new_path: "/home/gewei/b.txt".into(),
            },
            ControlMsg::FileDeleteRequest {
                path: "/home/gewei/b.txt".into(),
            },
            ControlMsg::FileTransferStart {
                id: 7,
                name: "sub/report.pdf".into(),
                total_bytes: 12345,
                dest_dir: "/tmp".into(),
                purpose: FileTransferPurpose::ClipboardStage {
                    batch_id: 99,
                    batch_total: 2,
                },
                conflict: FileConflictPolicy::Overwrite,
            },
            ControlMsg::FileTransferChunk {
                id: 7,
                offset: 0,
                data: vec![1, 2, 3, 4],
            },
            ControlMsg::FileTransferAck {
                id: 7,
                next_offset: 4,
            },
            ControlMsg::FileTransferFinish {
                id: 7,
                ok: true,
                error: None,
            },
            ControlMsg::FileTransferCancel { id: 7 },
            ControlMsg::SetStreamPaused { paused: true },
            ControlMsg::TerminalOpen {
                id: 1,
                cols: 120,
                rows: 32,
            },
            ControlMsg::TerminalInput {
                id: 1,
                data: b"ls -la\n".to_vec(),
            },
            ControlMsg::TerminalResize {
                id: 1,
                cols: 100,
                rows: 28,
            },
            ControlMsg::TerminalOutput {
                id: 1,
                data: b"hello\r\n".to_vec(),
            },
            ControlMsg::TerminalClose { id: 1 },
            ControlMsg::TerminalClosed {
                id: 1,
                exit_code: Some(0),
                error: None,
            },
            ControlMsg::TunnelOpen {
                stream_id: 42,
                target_host: "127.0.0.1".into(),
                target_port: 5432,
            },
            ControlMsg::TunnelOpened {
                stream_id: 42,
                ok: true,
                error: None,
            },
            ControlMsg::TunnelData {
                stream_id: 42,
                data: vec![0xde, 0xad, 0xbe, 0xef],
            },
            ControlMsg::TunnelClose { stream_id: 42 },
            ControlMsg::SendKeyCombo {
                keys: vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD],
            },
            ControlMsg::HostNotice {
                message: "Ctrl+Alt+Del requires Windows Service".into(),
            },
        ];

        for msg in samples {
            let encoded = WireFrame::Control(msg.clone()).encode_bytes().unwrap();
            let decoded = WireFrame::decode_bytes(encoded).unwrap();
            assert_eq!(decoded, WireFrame::Control(msg));
        }
    }

    #[test]
    fn reject_invalid_or_truncated_frame() {
        assert!(matches!(
            WireFrame::decode_bytes(Bytes::from_static(&[1, 0, 0])),
            Err(ProtoError::Truncated { .. })
        ));
        assert!(matches!(
            WireFrame::decode_bytes(Bytes::from_static(&[99, 0, 0, 0, 0])),
            Err(ProtoError::UnknownFrameType(99))
        ));
        // Header claims 20MB payload
        assert!(matches!(
            WireFrame::decode_bytes(Bytes::from_static(&[1, 0x01, 0x40, 0x00, 0x00])),
            Err(ProtoError::PayloadTooLarge(_))
        ));
    }
}
