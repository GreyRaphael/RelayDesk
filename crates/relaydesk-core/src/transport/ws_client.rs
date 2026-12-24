use crate::init_tls_provider;
use crate::transport::{DualSessionTransport, FrameChannel, TransportKind};
use anyhow::{Context, Result, anyhow, bail};
use relaydesk_proto::SessionChannel;
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::client::IntoClientRequest,
};
use url::Url;

#[derive(Debug, Clone)]
pub struct ServerEndpoint {
    /// Domain or `host:port`, e.g. `remote.gewei.fun` or `127.0.0.1:9000`.
    pub host: String,
    pub use_tls: bool,
    /// Optional HTTP CONNECT proxy URL, e.g. `http://127.0.0.1:1080`.
    pub http_proxy: Option<String>,
}

impl ServerEndpoint {
    /// Parse user-entered server address (e.g. `remote.gewei.fun`, `remote.gewei.fun:8443`,
    /// `https://remote.gewei.fun:8443`, `wss://remote.gewei.fun:8443`, or `http://127.0.0.1:9000`)
    /// into `(normalized_host, use_tls)`.
    pub fn parse_user_input(raw: &str) -> Option<(String, bool)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let (rest, use_tls) = if lower.starts_with("https://") {
            (&trimmed["https://".len()..], true)
        } else if lower.starts_with("wss://") {
            (&trimmed["wss://".len()..], true)
        } else if lower.starts_with("http://") {
            (&trimmed["http://".len()..], false)
        } else if lower.starts_with("ws://") {
            (&trimmed["ws://".len()..], false)
        } else {
            (trimmed, true)
        };
        let normalized = rest.trim().trim_end_matches('/').to_string();
        if normalized.is_empty() {
            return None;
        }
        Some((normalized, use_tls))
    }

    pub fn http_url(&self, path: &str) -> String {
        let scheme = if self.use_tls { "https" } else { "http" };
        format!("{scheme}://{}{path}", self.host.trim_end_matches('/'))
    }

    pub fn ws_url(&self, path: &str) -> String {
        let scheme = if self.use_tls { "wss" } else { "ws" };
        format!("{scheme}://{}{path}", self.host.trim_end_matches('/'))
    }
}

pub enum TransportStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Connect a WebSocket (`ws://` or `wss://`), optionally tunneling through an HTTP `CONNECT` proxy.
pub async fn connect_ws(
    ws_url: &str,
    bearer_token: Option<&str>,
    http_proxy: Option<&str>,
) -> Result<WebSocketStream<TransportStream>> {
    init_tls_provider();
    let parsed = Url::parse(ws_url).with_context(|| format!("invalid ws url: {ws_url}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("ws url missing host: {ws_url}"))?;
    let is_tls = match parsed.scheme() {
        "wss" => true,
        "ws" => false,
        other => bail!("unsupported ws scheme: {other}"),
    };
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_tls { 443 } else { 80 });
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');

    let tcp = if let Some(proxy_str) = http_proxy.filter(|s| !s.trim().is_empty()) {
        connect_via_http_proxy(proxy_str, host, port).await?
    } else {
        TcpStream::connect((connect_host, port))
            .await
            .with_context(|| format!("tcp connect to {host}:{port} failed"))?
    };
    let _ = tcp.set_nodelay(true);

    let stream = if is_tls {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("invalid TLS protocol versions")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(connect_host.to_owned())
            .map_err(|_| anyhow!("invalid TLS server name: {host}"))?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS handshake to {host}:{port} failed"))?;
        TransportStream::Tls(Box::new(tls))
    } else {
        TransportStream::Plain(tcp)
    };

    let mut req = ws_url.into_client_request()?;
    if let Some(tok) = bearer_token {
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {tok}")
                .parse()
                .context("invalid bearer token header")?,
        );
    }

    let (ws, _resp) = client_async(req, stream)
        .await
        .with_context(|| format!("websocket handshake failed for {ws_url}"))?;
    Ok(ws)
}

async fn connect_via_http_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let parsed = Url::parse(proxy_url).with_context(|| format!("invalid http proxy: {proxy_url}"))?;
    let proxy_host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("proxy missing host: {proxy_url}"))?;
    let proxy_port = parsed.port_or_known_default().unwrap_or(8080);

    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .with_context(|| format!("failed to connect to proxy {proxy_host}:{proxy_port}"))?;

    let req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut resp = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while resp.len() < 8192 {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            bail!("proxy closed connection during CONNECT handshake");
        }
        resp.push(byte[0]);
        if resp.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let header_str = String::from_utf8_lossy(&resp);
    let status_line = header_str.lines().next().unwrap_or_default();
    if !status_line.contains(" 200") {
        bail!("HTTP proxy CONNECT rejected: {status_line}");
    }
    Ok(stream)
}

/// Open both `video` and `ctrl` relay WebSocket channels for a session.
pub async fn connect_relay_session(
    endpoint: &ServerEndpoint,
    session_id: &str,
    session_token: &str,
    role: &str,
) -> Result<DualSessionTransport> {
    let video_path = format!(
        "/ws/session/{session_id}?role={role}&ch={}&token={session_token}",
        channel_str(SessionChannel::Video)
    );
    let ctrl_path = format!(
        "/ws/session/{session_id}?role={role}&ch={}&token={session_token}",
        channel_str(SessionChannel::Ctrl)
    );

    let video_url = endpoint.ws_url(&video_path);
    let ctrl_url = endpoint.ws_url(&ctrl_path);

    let (video_ws, ctrl_ws) = tokio::try_join!(
        connect_ws(&video_url, None, endpoint.http_proxy.as_deref()),
        connect_ws(&ctrl_url, None, endpoint.http_proxy.as_deref())
    )?;

    Ok(DualSessionTransport {
        kind: TransportKind::RelayWss,
        video: FrameChannel::from_ws(video_ws),
        ctrl: FrameChannel::from_ws(ctrl_ws),
    })
}

fn channel_str(ch: SessionChannel) -> &'static str {
    match ch {
        SessionChannel::Video => "video",
        SessionChannel::Ctrl => "ctrl",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_custom_port_and_schemes() {
        let (host, tls) = ServerEndpoint::parse_user_input("https://remote.gewei.fun:8443/").unwrap();
        assert_eq!(host, "remote.gewei.fun:8443");
        assert!(tls);
        let ep = ServerEndpoint {
            host,
            use_tls: tls,
            http_proxy: None,
        };
        assert_eq!(ep.http_url("/api/login"), "https://remote.gewei.fun:8443/api/login");
        assert_eq!(ep.ws_url("/ws/agent"), "wss://remote.gewei.fun:8443/ws/agent");
        let parsed = Url::parse(&ep.ws_url("/ws/agent")).unwrap();
        assert_eq!(parsed.host_str(), Some("remote.gewei.fun"));
        assert_eq!(parsed.port_or_known_default(), Some(8443));

        assert_eq!(
            ServerEndpoint::parse_user_input("wss://remote.gewei.fun:8443"),
            Some(("remote.gewei.fun:8443".to_string(), true))
        );
        assert_eq!(
            ServerEndpoint::parse_user_input("remote.gewei.fun:8443"),
            Some(("remote.gewei.fun:8443".to_string(), true))
        );
        assert_eq!(
            ServerEndpoint::parse_user_input("remote.gewei.fun"),
            Some(("remote.gewei.fun".to_string(), true))
        );
        assert_eq!(
            ServerEndpoint::parse_user_input("HTTP://127.0.0.1:9000/"),
            Some(("127.0.0.1:9000".to_string(), false))
        );
        assert_eq!(
            ServerEndpoint::parse_user_input("ws://127.0.0.1:9000"),
            Some(("127.0.0.1:9000".to_string(), false))
        );
    }
}
