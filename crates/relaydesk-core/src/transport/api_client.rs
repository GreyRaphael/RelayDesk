use crate::transport::ws_client::{ServerEndpoint, TransportStream, connect_transport};
use anyhow::{Context, Result, anyhow, bail};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceInfo, DeviceListResponse, LoginRequest,
    LoginResponse,
};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const API_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Idle TTL for pooled HTTP/1.1 Keep-Alive connections to the relay REST API.
const KEEP_ALIVE_IDLE_TTL: Duration = Duration::from_secs(45);
const MAX_POOLED_ENDPOINTS: usize = 8;

struct PooledApiConn {
    stream: TransportStream,
    host_header: String,
    parked_at: Instant,
}

fn idle_api_pool() -> &'static Mutex<HashMap<ServerEndpoint, PooledApiConn>> {
    static POOL: OnceLock<Mutex<HashMap<ServerEndpoint, PooledApiConn>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn take_pooled_conn(endpoint: &ServerEndpoint) -> Option<(TransportStream, String)> {
    let mut guard = idle_api_pool().lock().ok()?;
    let pooled = guard.remove(endpoint)?;
    if pooled.parked_at.elapsed() <= KEEP_ALIVE_IDLE_TTL {
        Some((pooled.stream, pooled.host_header))
    } else {
        None
    }
}

fn return_pooled_conn(endpoint: &ServerEndpoint, stream: TransportStream, host_header: String) {
    if let Ok(mut guard) = idle_api_pool().lock() {
        let now = Instant::now();
        guard.retain(|_, v| now.saturating_duration_since(v.parked_at) <= KEEP_ALIVE_IDLE_TTL);
        if guard.len() >= MAX_POOLED_ENDPOINTS && !guard.contains_key(endpoint) {
            guard.clear();
        }
        guard.insert(
            endpoint.clone(),
            PooledApiConn {
                stream,
                host_header,
                parked_at: now,
            },
        );
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
    keep_alive: bool,
}

enum HttpExchangeError {
    /// Pooled connection died cleanly before any response bytes arrived; safe to retry once.
    StaleIdleConn,
    Fatal(anyhow::Error),
}

impl From<anyhow::Error> for HttpExchangeError {
    fn from(e: anyhow::Error) -> Self {
        Self::Fatal(e)
    }
}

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
        self.create_session_with_options(
            auth_token,
            target_device_id,
            Vec::new(),
            relaydesk_proto::SessionMode::Desktop,
        )
        .await
    }

    pub async fn create_session_with_codecs(
        &self,
        auth_token: &str,
        target_device_id: &str,
        supported_codecs: Vec<relaydesk_proto::VideoCodec>,
    ) -> Result<CreateSessionResponse> {
        self.create_session_with_options(
            auth_token,
            target_device_id,
            supported_codecs,
            relaydesk_proto::SessionMode::Desktop,
        )
        .await
    }

    pub async fn create_session_with_options(
        &self,
        auth_token: &str,
        target_device_id: &str,
        supported_codecs: Vec<relaydesk_proto::VideoCodec>,
        mode: relaydesk_proto::SessionMode,
    ) -> Result<CreateSessionResponse> {
        let body = CreateSessionRequest {
            target_device_id: target_device_id.to_string(),
            supported_codecs,
            mode,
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
        let payload = match body {
            Some(b) => serde_json::to_vec(b).context("failed to serialize JSON request")?,
            None => Vec::new(),
        };

        // Try a warm pooled HTTP/1.1 Keep-Alive connection first (saves TCP + TLS RTTs on
        // `POST /api/sessions` right after `GET /api/devices`). If the idle socket closed before
        // returning any bytes, transparently dial a fresh transport once.
        let resp = if let Some((mut stream, host_header)) = take_pooled_conn(&self.endpoint) {
            match exchange_http_request(
                &mut stream,
                method,
                path,
                &host_header,
                bearer_token,
                &payload,
                true,
            )
            .await
            {
                Ok(resp) => {
                    if resp.keep_alive {
                        return_pooled_conn(&self.endpoint, stream, host_header);
                    }
                    resp
                }
                Err(HttpExchangeError::StaleIdleConn) => {
                    let (mut fresh, fresh_host) = connect_transport(&self.endpoint).await?;
                    let resp = match exchange_http_request(
                        &mut fresh,
                        method,
                        path,
                        &fresh_host,
                        bearer_token,
                        &payload,
                        false,
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(HttpExchangeError::Fatal(e)) => return Err(e),
                        Err(HttpExchangeError::StaleIdleConn) => {
                            bail!("server closed fresh connection before sending HTTP response")
                        }
                    };
                    if resp.keep_alive {
                        return_pooled_conn(&self.endpoint, fresh, fresh_host);
                    }
                    resp
                }
                Err(HttpExchangeError::Fatal(e)) => return Err(e),
            }
        } else {
            let (mut stream, host_header) = connect_transport(&self.endpoint).await?;
            let resp = match exchange_http_request(
                &mut stream,
                method,
                path,
                &host_header,
                bearer_token,
                &payload,
                false,
            )
            .await
            {
                Ok(r) => r,
                Err(HttpExchangeError::Fatal(e)) => return Err(e),
                Err(HttpExchangeError::StaleIdleConn) => {
                    bail!("server closed fresh connection before sending HTTP response")
                }
            };
            if resp.keep_alive {
                return_pooled_conn(&self.endpoint, stream, host_header);
            }
            resp
        };

        if !(200..300).contains(&resp.status) {
            let msg = String::from_utf8_lossy(&resp.body).trim().to_string();
            if msg.is_empty() {
                bail!("HTTP {}", resp.status);
            } else {
                bail!("HTTP {}: {msg}", resp.status);
            }
        }
        serde_json::from_slice::<Resp>(&resp.body).context("invalid JSON response body")
    }
}

async fn exchange_http_request<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    stream: &mut S,
    method: &str,
    path: &str,
    host_header: &str,
    bearer_token: Option<&str>,
    payload: &[u8],
    is_reused: bool,
) -> std::result::Result<HttpResponse, HttpExchangeError> {
    let mut req_buf = Vec::with_capacity(256 + payload.len());
    req_buf.extend_from_slice(
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: keep-alive\r\n"
        )
        .as_bytes(),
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
    req_buf.extend_from_slice(payload);

    if let Err(e) = stream.write_all(&req_buf).await {
        return if is_reused {
            Err(HttpExchangeError::StaleIdleConn)
        } else {
            Err(HttpExchangeError::Fatal(e.into()))
        };
    }
    if let Err(e) = stream.flush().await {
        return if is_reused {
            Err(HttpExchangeError::StaleIdleConn)
        } else {
            Err(HttpExchangeError::Fatal(e.into()))
        };
    }

    read_http_response(stream, is_reused).await
}

async fn read_http_response<S: AsyncReadExt + Unpin>(
    stream: &mut S,
    is_reused: bool,
) -> std::result::Result<HttpResponse, HttpExchangeError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err(anyhow!("HTTP response headers exceeded {MAX_HEADER_BYTES} bytes").into());
        }
        let n = match stream.read(&mut chunk).await {
            Ok(n) => n,
            Err(e) if is_reused && raw.is_empty() => {
                let _ = e;
                return Err(HttpExchangeError::StaleIdleConn);
            }
            Err(e) => return Err(HttpExchangeError::Fatal(e.into())),
        };
        if n == 0 {
            return if is_reused && raw.is_empty() {
                Err(HttpExchangeError::StaleIdleConn)
            } else {
                Err(anyhow!("server closed connection before completing HTTP headers").into())
            };
        }
        raw.extend_from_slice(&chunk[..n]);
    }

    let head_str = std::str::from_utf8(&raw[..header_end - 4])
        .context("HTTP response headers are not valid UTF-8")?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let is_http_1_0 = status_line.starts_with("HTTP/1.0");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?
        .parse()
        .with_context(|| format!("invalid HTTP status code in: {status_line}"))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_close = is_http_1_0;
    let mut conn_keep_alive = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.eq_ignore_ascii_case("connection") {
                let low = v.to_ascii_lowercase();
                if low.split(',').any(|tok| tok.trim() == "close") {
                    conn_close = true;
                }
                if low.split(',').any(|tok| tok.trim() == "keep-alive") {
                    conn_keep_alive = true;
                }
            }
        }
    }
    let allow_keep_alive = if is_http_1_0 {
        conn_keep_alive && !conn_close
    } else {
        !conn_close
    };

    let mut body_raw = raw[header_end..].to_vec();
    if (100..200).contains(&status) || status == 204 || status == 304 {
        let clean_boundary = body_raw.is_empty();
        return Ok(HttpResponse {
            status,
            body: Vec::new(),
            keep_alive: allow_keep_alive && clean_boundary,
        });
    }
    if is_chunked {
        let (decoded, clean_boundary) = read_chunked_body(stream, body_raw).await?;
        return Ok(HttpResponse {
            status,
            body: decoded,
            keep_alive: allow_keep_alive && clean_boundary,
        });
    }

    if let Some(len) = content_length {
        if len > MAX_BODY_BYTES {
            return Err(anyhow!("HTTP response body too large ({len} bytes)").into());
        }
        while body_raw.len() < len {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| HttpExchangeError::Fatal(e.into()))?;
            if n == 0 {
                return Err(anyhow!(
                    "server closed connection mid-body (got {} of {len} bytes)",
                    body_raw.len()
                )
                .into());
            }
            body_raw.extend_from_slice(&chunk[..n]);
        }
        let clean_boundary = body_raw.len() == len;
        body_raw.truncate(len);
        return Ok(HttpResponse {
            status,
            body: body_raw,
            keep_alive: allow_keep_alive && clean_boundary,
        });
    }

    // No Content-Length and not chunked: read until EOF (connection cannot be reused).
    loop {
        if body_raw.len() >= MAX_BODY_BYTES {
            return Err(anyhow!("HTTP response body exceeded {MAX_BODY_BYTES} bytes").into());
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| HttpExchangeError::Fatal(e.into()))?;
        if n == 0 {
            break;
        }
        let allow = (MAX_BODY_BYTES - body_raw.len()).min(n);
        body_raw.extend_from_slice(&chunk[..allow]);
    }

    Ok(HttpResponse {
        status,
        body: body_raw,
        keep_alive: false,
    })
}

/// Incrementally read and decode an HTTP/1.1 `Transfer-Encoding: chunked` body without waiting
/// for TCP EOF, returning `(decoded_body, clean_boundary_for_keep_alive)`.
async fn read_chunked_body<S: AsyncReadExt + Unpin>(
    stream: &mut S,
    mut buf: Vec<u8>,
) -> Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut pos = 0usize;

    loop {
        // Ensure the chunk-size CRLF line is present in `buf[pos..]`.
        let crlf_rel = loop {
            if let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                break rel;
            }
            if buf.len() - pos > 4096 {
                bail!("chunked size line too long");
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("truncated HTTP chunked size line");
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let size_str = std::str::from_utf8(&buf[pos..pos + crlf_rel])
            .context("invalid UTF-8 in chunk size")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid hex chunk size '{size_str}'"))?;
        pos += crlf_rel + 2;

        if size == 0 {
            // Consume optional trailer headers terminated by an empty CRLF line.
            loop {
                if buf[pos..].starts_with(b"\r\n") {
                    pos += 2;
                    break;
                }
                if let Some(rel) = buf[pos..].windows(4).position(|w| w == b"\r\n\r\n") {
                    pos += rel + 4;
                    break;
                }
                if buf.len() - pos > MAX_HEADER_BYTES {
                    bail!("HTTP chunked trailers exceeded {MAX_HEADER_BYTES} bytes");
                }
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    // Server closed immediately after `0\r\n`; body is complete, don't reuse.
                    return Ok((out, false));
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return Ok((out, pos == buf.len()));
        }

        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            bail!("HTTP chunked response body exceeded {MAX_BODY_BYTES} bytes");
        }
        let need_end = pos + size + 2;
        while buf.len() < need_end {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("truncated HTTP chunk payload");
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if &buf[pos + size..pos + size + 2] != b"\r\n" {
            bail!("missing CRLF after HTTP chunk payload");
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        pos = need_end;

        // Compact already-consumed prefix periodically to keep buffer bounded.
        if pos >= 8192 {
            buf.drain(..pos);
            pos = 0;
        }
    }
}

#[cfg(test)]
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn decodes_chunked_http_bodies_cleanly() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), b"hello world");
    }

    #[tokio::test]
    async fn api_client_reuses_keep_alive_connection_and_retries_stale_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let server = tokio::spawn(async move {
            // Connection #1: serves 2 keep-alive requests (Content-Length + Chunked), then closes.
            let (mut sock, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let body1 = r#"{"devices":[]}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body1}",
                body1.len()
            );
            sock.write_all(resp1.as_bytes()).await.unwrap();

            // Second request on the SAME socket using Transfer-Encoding: chunked.
            let _ = sock.read(&mut req_buf).await.unwrap();
            let resp2 = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\ne\r\n{\"devices\":[]}\r\n0\r\n\r\n";
            sock.write_all(resp2.as_bytes()).await.unwrap();
            // Close the idle socket so the 3rd request exercises stale keep-alive retry!
            drop(sock);

            // Connection #2: accepts the retried 3rd request.
            let (mut sock2, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let _ = sock2.read(&mut req_buf).await.unwrap();
            let resp3 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body1}",
                body1.len()
            );
            sock2.write_all(resp3.as_bytes()).await.unwrap();
        });

        let api = RelayApiClient::new(ServerEndpoint {
            host: addr.to_string(),
            use_tls: false,
            ..Default::default()
        })
        .unwrap();

        assert!(api.list_devices("tok").await.unwrap().is_empty());
        assert!(api.list_devices("tok").await.unwrap().is_empty());
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "sequential REST requests must reuse one HTTP/1.1 Keep-Alive connection"
        );

        // Wait briefly so the server's FIN reaches the client before the 3rd request.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(api.list_devices("tok").await.unwrap().is_empty());
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "stale closed keep-alive socket must transparently retry on a fresh connection"
        );

        server.await.unwrap();
    }
}
