use serde::{Deserialize, Serialize};

pub const WINDOWS_SERVICE_NAME: &str = "RelayDeskService";
pub const WINDOWS_SERVICE_DISPLAY_NAME: &str = "RelayDesk Remote Desktop Service";
pub const WINDOWS_SERVICE_PIPE: &str = r"\\.\pipe\relaydesk-service";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServiceRequest {
    Status,
    ReloadConfig,
    SendSas,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServiceResponse {
    Status {
        running: bool,
        active_session_id: u32,
        worker_pid: Option<u32>,
        config_path: String,
    },
    Ok,
    Error {
        message: String,
    },
}

pub fn encode_line<T: Serialize>(msg: &T) -> Result<String, serde_json::Error> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    Ok(s)
}

pub fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_service_ipc_messages() {
        for req in [
            ServiceRequest::Status,
            ServiceRequest::ReloadConfig,
            ServiceRequest::SendSas,
        ] {
            let line = encode_line(&req).unwrap();
            assert!(line.ends_with('\n'));
            let parsed: ServiceRequest = decode_line(&line).unwrap();
            assert_eq!(parsed, req);
        }

        let resp = ServiceResponse::Status {
            running: true,
            active_session_id: 1,
            worker_pid: Some(4321),
            config_path: r"C:\ProgramData\relaydesk\config.json".into(),
        };
        let line = encode_line(&resp).unwrap();
        let parsed: ServiceResponse = decode_line(&line).unwrap();
        assert_eq!(parsed, resp);
    }
}
