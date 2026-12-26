use crate::transport::ws_client::{ServerEndpoint, connect_transport};
use anyhow::{Context, Result, anyhow, bail};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceInfo, DeviceListResponse, LoginRequest,
    LoginResponse,
};
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const API_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Async REST client sharing [`connect_transport`] with the WebSocket transport so
/// HTTP proxy, TLS SNI override, SHA-256 cert pinning, and skip-verify apply uniformly.
#[derive(Clone)]
pub struct RelayApiClient {
    endpoint: ServerEndpoint,
}

impl RelayApiClient {
    pub fn new(endpoint: ServerEndpoint) -> Result<Self> {
        if endpoint.host.trim().is_empty() {
            bail!("relay server address is empty");
        }
        Ok(Self { endpoint })
    }

    pub fn endpoint(&self) -> &ServerEndpoint {
        &self.endpoint
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<LoginResponse> {
        let body = LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        };
        self.request_json("POST", "/api/login", None, Some(&body))
            .await
            .context("login request failed")
    }

    pub async fn list_devices(&self, auth_token: &str) -> Result<Vec<DeviceInfo>> {
        let list: DeviceListResponse = self
            .request_json::<(), _>("GET", "/api/devices", Some(auth_token), None)
            .await
            .context("list_devices request failed")?;
        Ok(list.devices)
    }

    pub async fn create_session(
        &self,
        auth_token: &str,
        target_device_id: &str,
    ) -> Result<CreateSessionResponse> {
        let body = CreateSessionRequest {
            target_device_id: target_device_id.to_string(),
        };
        self.request_json("POST", "/api/sessions", Some(auth_token), Some(&body))
            .await
            .context("create_session request failed")
    }

    async fn request_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        bearer_token: Option<&str>,
        body: Option<&Req>,
    ) -> Result<Resp> {
        tokio::time::timeout(
            API_TIMEOUT,
            self.request_json_inner(method, path, bearer_token, body),
        )
        .await
        .map_err(|_| anyhow!("request to {path} timed out after {}s", API_TIMEOUT.as_secs()))?
    }

    async fn request_json_inner<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        bearer_token: Option<&str>,
        body: Option<&Req>,
    ) -> Result<Resp> {
        let (mut stream, host_header) = connect_transport(&self.endpoint).await?;

        let payload = match body {
            Some(b) => serde_json::to_vec(b).context("failed to serialize JSON request")?,
            None => Vec::new(),
        };

        let mut req_buf = Vec::with_capacity(256 + payload.len());
        req_buf.extend_from_slice(
            format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n").as_bytes(),
        );
        if let Some(tok) = bearer_token {
            req_buf.extend_from_slice(format!("Authorization: Bearer {tok}\r\n").as_bytes());
        }
        if !payload.is_empty() {
            req_buf.extend_from_slice(
                format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    payload.len()
                )
                .as_bytes(),
            );
        }
        req_buf.extend_from_slice(b"\r\n");
        req_buf.extend_from_slice(&payload);

        stream.write_all(&req_buf).await?;
        stream.flush().await?;

        let (status, resp_body) = read_http_response(&mut stream).await?;
        if !(200..300).contains(&status) {
            let msg = String::from_utf8_lossy(&resp_body).trim().to_string();
            if msg.is_empty() {
                bail!("HTTP {status}");
            } else {
                bail!("HTTP {status}: {msg}");
            }
        }
        serde_json::from_slice::<Resp>(&resp_body).context("invalid JSON response body")
    }
}

async fn read_http_response<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<(u16, Vec<u8>)> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            bail!("HTTP response headers exceeded {MAX_HEADER_BYTES} bytes");
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            bail!("server closed connection before completing HTTP headers");
        }
        raw.extend_from_slice(&chunk[..n]);
    }

    let head_str = std::str::from_utf8(&raw[..header_end - 4])
        .context("HTTP response headers are not valid UTF-8")?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?
        .parse()
        .with_context(|| format!("invalid HTTP status code in: {status_line}"))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let mut body_raw = raw[header_end..].to_vec();
    if let Some(len) = content_length {
        if len > MAX_BODY_BYTES {
            bail!("HTTP response body too large ({len} bytes)");
        }
        while body_raw.len() < len {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            body_raw.extend_from_slice(&chunk[..n]);
        }
        body_raw.truncate(len);
        return Ok((status, body_raw));
    }

    // Read until EOF (we sent `Connection: close`), bounding size to MAX_BODY_BYTES.
    loop {
        if body_raw.len() >= MAX_BODY_BYTES {
            bail!("HTTP response body exceeded {MAX_BODY_BYTES} bytes");
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let allow = (MAX_BODY_BYTES - body_raw.len()).min(n);
        body_raw.extend_from_slice(&chunk[..allow]);
    }

    if is_chunked {
        let decoded = decode_chunked(&body_raw)?;
        Ok((status, decoded))
    } else {
        Ok((status, body_raw))
    }
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            bail!("truncated HTTP chunked size line");
        };
        let size_str = std::str::from_utf8(&input[..crlf])
            .context("invalid UTF-8 in chunk size")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid hex chunk size '{size_str}'"))?;
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size + 2 {
            bail!("truncated HTTP chunk payload");
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_chunked_http_bodies_cleanly() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), b"hello world");
    }
}
