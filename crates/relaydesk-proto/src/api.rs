use crate::frame::VideoCodec;
use serde::{Deserialize, Serialize};

pub const LAN_DISCOVERY_PORT: u16 = 21120;
pub const LAN_MAGIC: &[u8; 4] = b"RDSK";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResponse {
    pub token: String,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub lan_addrs: Vec<String>,
    pub direct_port: Option<u16>,
    pub online: bool,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceListResponse {
    pub devices: Vec<DeviceInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub target_device_id: String,
    /// Ordered video codecs decodable by the viewer (optional for older clients/servers).
    #[serde(default)]
    pub supported_codecs: Vec<VideoCodec>,
    /// Requested session mode (defaults to `Desktop` for older clients).
    #[serde(default)]
    pub mode: SessionMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    pub session_token: String,
    pub target_lan_addrs: Vec<String>,
    pub target_direct_port: Option<u16>,
    /// Negotiated session mode echoed by v0.9.0+ servers (defaults to `Desktop` on older servers).
    #[serde(default)]
    pub mode: SessionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionChannel {
    Video,
    Ctrl,
}

/// Requested session mode (desktop streaming vs headless control-only tools).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Desktop,
    Terminal,
    FileTransfer,
}

impl SessionMode {
    pub const fn uses_video(self) -> bool {
        matches!(self, Self::Desktop)
    }
}

/// Control messages sent by a host agent over `/ws/agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentToServer {
    Register {
        device_id: String,
        name: String,
        os: String,
        lan_addrs: Vec<String>,
        direct_port: Option<u16>,
    },
    Heartbeat,
    SessionAccepted {
        session_id: String,
    },
    SessionRejected {
        session_id: String,
        reason: String,
    },
}

/// Control messages pushed by server to a host agent over `/ws/agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToAgent {
    Registered {
        device_id: String,
    },
    SessionInvite {
        session_id: String,
        session_token: String,
        viewer_name: String,
        /// Ordered video codecs decodable by the inviting viewer (empty on older servers).
        #[serde(default)]
        viewer_codecs: Vec<VideoCodec>,
        /// Requested session mode (defaults to `Desktop` on older servers).
        #[serde(default)]
        mode: SessionMode,
    },
    Pong,
    Error {
        message: String,
    },
}

/// First message exchanged on a direct LAN TCP connection to authenticate and select channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectHandshake {
    pub protocol_version: u8,
    pub session_token: String,
    pub channel: SessionChannel,
    /// Requested session mode (defaults to `Desktop` for older clients).
    #[serde(default)]
    pub mode: SessionMode,
}

/// Machine-readable reason why a host rejected a direct LAN TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectRejectReason {
    /// Host has not configured a LAN direct PIN (uninvited direct access is disabled).
    PinNotConfigured,
    /// Provided PIN / token does not match the host's configured LAN PIN.
    InvalidPin,
    /// Client and host protocol versions do not match.
    UnsupportedProtocol,
}

/// Host reply sent immediately after validating `DirectHandshake` on each direct TCP channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DirectHandshakeReply {
    Ok,
    Rejected {
        reason: DirectRejectReason,
        message: String,
    },
}

/// UDP broadcast discovery packet for zero-relay LAN mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LanBeacon {
    Ping {
        device_id: String,
    },
    Pong {
        device_id: String,
        name: String,
        os: String,
        direct_port: u16,
        pin_configured: bool,
    },
}

impl LanBeacon {
    pub fn encode(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(LAN_MAGIC);
        serde_json::to_writer(&mut out, self)?;
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() <= LAN_MAGIC.len() || &bytes[..LAN_MAGIC.len()] != LAN_MAGIC {
            return None;
        }
        serde_json::from_slice(&bytes[LAN_MAGIC.len()..]).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_lan_beacon() {
        let pong = LanBeacon::Pong {
            device_id: "dev-1".to_string(),
            name: "win10-office".to_string(),
            os: "windows".to_string(),
            direct_port: 21121,
            pin_configured: true,
        };
        let bytes = pong.encode().unwrap();
        assert_eq!(LanBeacon::decode(&bytes), Some(pong));
        assert_eq!(LanBeacon::decode(b"BAD!{}"), None);

        let reply = DirectHandshakeReply::Rejected {
            reason: DirectRejectReason::InvalidPin,
            message: "invalid pin".to_string(),
        };
        let encoded = serde_json::to_vec(&reply).unwrap();
        assert_eq!(
            serde_json::from_slice::<DirectHandshakeReply>(&encoded).unwrap(),
            reply
        );
    }

    #[test]
    fn session_api_codecs_default_for_legacy_json() {
        let req: CreateSessionRequest =
            serde_json::from_str(r#"{"target_device_id":"dev-1"}"#).unwrap();
        assert!(req.supported_codecs.is_empty());
        assert_eq!(req.mode, SessionMode::Desktop);

        let resp: CreateSessionResponse = serde_json::from_str(
            r#"{"session_id":"s1","session_token":"t1","target_lan_addrs":[],"target_direct_port":null}"#,
        )
        .unwrap();
        assert_eq!(resp.mode, SessionMode::Desktop);

        let invite: ServerToAgent = serde_json::from_str(
            r#"{"type":"session_invite","session_id":"s1","session_token":"t1","viewer_name":"u1"}"#,
        )
        .unwrap();
        assert!(matches!(
            invite,
            ServerToAgent::SessionInvite {
                viewer_codecs,
                mode: SessionMode::Desktop,
                ..
            } if viewer_codecs.is_empty()
        ));

        let hs: DirectHandshake = serde_json::from_str(
            r#"{"protocol_version":3,"session_token":"t1","channel":"ctrl"}"#,
        )
        .unwrap();
        assert_eq!(hs.mode, SessionMode::Desktop);

        for mode in [SessionMode::Terminal, SessionMode::FileTransfer] {
            assert!(!mode.uses_video());
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(serde_json::from_str::<SessionMode>(&json).unwrap(), mode);
        }
        assert!(SessionMode::Desktop.uses_video());
    }
}
