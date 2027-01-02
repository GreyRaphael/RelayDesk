use crate::init_tls_provider;
use crate::transport::{DualSessionTransport, FrameChannel, TransportKind};
use anyhow::{Context, Result, anyhow, bail};
use relaydesk_proto::SessionChannel;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::client::IntoClientRequest,
};
use url::Url;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ServerEndpoint {
    /// Domain or `host:port`, e.g. `remote.gewei.fun`, `1.2.3.4:443`, or `127.0.0.1:9000`.
    pub host: String,
    pub use_tls: bool,
    /// Optional HTTP CONNECT proxy URL, e.g. `http://127.0.0.1:1080`.
    pub http_proxy: Option<String>,
    /// Optional TLS ClientHello SNI override (e.g. `www.microsoft.com`), independent of TCP dial host.
    /// When set without `tls_cert_sha256`, CA/hostname verification is skipped automatically (wstunnel-style).
    pub tls_sni_override: Option<String>,
    /// Optional server certificate SHA-256 fingerprint pin (64 hex chars, `:` / spaces allowed).
    /// Takes precedence over `tls_sni_override` auto-skip, `tls_insecure_skip_verify`, and public CA roots.
    pub tls_cert_sha256: Option<String>,
    /// Skip TLS CA/hostname certificate verification (e.g. self-signed cert without SNI override).
    pub tls_insecure_skip_verify: bool,
}

impl ServerEndpoint {
    /// Parse user-entered server address (e.g. `remote.gewei.fun`, `remote.gewei.fun:8443`,
    /// `https://remote.gewei.fun:8443`, `wss://1.2.3.4:443`, or `http://127.0.0.1:9000`)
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

/// Parse a user-supplied SHA-256 certificate fingerprint into 32 raw bytes.
/// Accepts optional `sha256:` prefix, colons, hyphens, spaces, and mixed hex case.
pub fn parse_sha256_pin(raw: &str) -> Result<[u8; 32]> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    let hex: String = stripped
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '\t'))
        .collect();
    if hex.len() != 64 {
        bail!(
            "invalid SHA-256 certificate fingerprint: expected 64 hex characters, got {}",
            hex.len()
        );
    }
    let mut out = [0u8; 32];
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| anyhow!("invalid non-ASCII character in SHA-256 fingerprint"))?;
        out[idx] = u8::from_str_radix(s, 16)
            .with_context(|| format!("invalid hex byte '{s}' in SHA-256 fingerprint"))?;
    }
    Ok(out)
}

/// Format raw DER certificate SHA-256 digest as lowercase 64-char hex.
pub fn cert_der_sha256_hex(der: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, der);
    let mut out = String::with_capacity(64);
    for b in digest.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug)]
struct PinnedOrInsecureVerifier {
    expected_sha256: Option<[u8; 32]>,
    algs: WebPkiSupportedAlgorithms,
}

impl PinnedOrInsecureVerifier {
    fn pinned(expected_sha256: [u8; 32], algs: WebPkiSupportedAlgorithms) -> Self {
        Self {
            expected_sha256: Some(expected_sha256),
            algs,
        }
    }

    fn insecure(algs: WebPkiSupportedAlgorithms) -> Self {
        Self {
            expected_sha256: None,
            algs,
        }
    }
}

impl ServerCertVerifier for PinnedOrInsecureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        if let Some(expected) = &self.expected_sha256 {
            let actual = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
            let diff = actual
                .as_ref()
                .iter()
                .zip(expected.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b));
            if diff != 0 {
                let got_hex = cert_der_sha256_hex(end_entity.as_ref());
                return Err(RustlsError::InvalidCertificate(CertificateError::Other(
                    OtherError(Arc::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("server TLS certificate SHA-256 mismatch (got {got_hex})"),
                    ))),
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TlsVerifyKey {
    Pinned([u8; 32]),
    /// When SNI override is active, scope the session-ticket cache by target `endpoint.host`
    /// so two different servers masquerading under the same SNI never collide in rustls's
    /// `ServerName`-keyed ticket store.
    Insecure { sni_origin: Option<String> },
    WebPkiRoots,
}

/// Return a cached `Arc<rustls::ClientConfig>` scoped strictly to the endpoint's certificate
/// verification policy so TLS 1.3 session tickets / TLS 1.2 session IDs are resumed across
/// REST API calls and dual-channel WebSocket handshakes without ever mixing verification modes.
fn get_or_create_tls_config(endpoint: &ServerEndpoint) -> Result<Arc<ClientConfig>> {
    const MAX_CACHED_TLS_CONFIGS: usize = 32;
    static CACHE: OnceLock<Mutex<HashMap<TlsVerifyKey, Arc<ClientConfig>>>> = OnceLock::new();

    let pin = endpoint
        .tls_cert_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_sha256_pin)
        .transpose()?;

    let sni_override = endpoint
        .tls_sni_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let key = if let Some(expected_sha256) = pin {
        TlsVerifyKey::Pinned(expected_sha256)
    } else if endpoint.tls_insecure_skip_verify || sni_override.is_some() {
        TlsVerifyKey::Insecure {
            sni_origin: sni_override.map(|_| endpoint.host.trim().to_ascii_lowercase()),
        }
    } else {
        TlsVerifyKey::WebPkiRoots
    };

    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(existing) = guard.get(&key)
    {
        return Ok(Arc::clone(existing));
    }

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let algs = provider.signature_verification_algorithms;
    let mut tls_cfg = match &key {
        TlsVerifyKey::Pinned(expected_sha256) => ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("invalid TLS protocol versions")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedOrInsecureVerifier::pinned(
                *expected_sha256,
                algs,
            )))
            .with_no_client_auth(),
        TlsVerifyKey::Insecure { .. } => {
            tracing::warn!(
                host = %endpoint.host,
                sni = ?sni_override,
                "TLS certificate verification disabled (no tls_cert_sha256 pin configured)"
            );
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .context("invalid TLS protocol versions")?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedOrInsecureVerifier::insecure(algs)))
                .with_no_client_auth()
        }
        TlsVerifyKey::WebPkiRoots => {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .context("invalid TLS protocol versions")?
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
    };
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let arc_cfg = Arc::new(tls_cfg);

    if let Ok(mut guard) = map.lock() {
        if guard.len() >= MAX_CACHED_TLS_CONFIGS {
            guard.clear();
        }
        return Ok(Arc::clone(guard.entry(key).or_insert_with(|| Arc::clone(&arc_cfg))));
    }
    Ok(arc_cfg)
}

/// Establish a TCP (or HTTP CONNECT proxied) + optional TLS stream for `endpoint`.
/// Shared by both REST API requests and WebSocket connections so SNI override,
/// SHA-256 certificate pinning, skip-verify, and TLS session resumption apply uniformly.
pub(crate) async fn connect_transport(
    endpoint: &ServerEndpoint,
) -> Result<(TransportStream, String)> {
    init_tls_provider();
    let probe_url = endpoint.http_url("/");
    let parsed = Url::parse(&probe_url)
        .with_context(|| format!("invalid server endpoint: {}", endpoint.host))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("server endpoint missing host: {}", endpoint.host))?;
    let default_port = if endpoint.use_tls { 443 } else { 80 };
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let host_header = if port == default_port {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };

    let tcp = if let Some(proxy_str) = endpoint
        .http_proxy
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        connect_via_http_proxy(proxy_str, host, port).await?
    } else {
        TcpStream::connect((connect_host, port))
            .await
            .with_context(|| format!("tcp connect to {host}:{port} failed"))?
    };
    let _ = tcp.set_nodelay(true);

    let stream = if endpoint.use_tls {
        let tls_cfg = get_or_create_tls_config(endpoint)?;
        let sni_override = endpoint
            .tls_sni_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sni_target = sni_override.unwrap_or(connect_host);
        let server_name = ServerName::try_from(sni_target.to_owned())
            .map_err(|_| anyhow!("invalid TLS SNI server name: '{sni_target}'"))?;
        let connector = TlsConnector::from(tls_cfg);
        let tls = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS handshake to {host}:{port} (SNI={sni_target}) failed"))?;
        TransportStream::Tls(Box::new(tls))
    } else {
        TransportStream::Plain(tcp)
    };

    Ok((stream, host_header))
}

/// Connect a WebSocket to `endpoint` + `path`, applying all endpoint proxy/SNI/cert settings.
pub async fn connect_ws_endpoint(
    endpoint: &ServerEndpoint,
    path: &str,
    bearer_token: Option<&str>,
) -> Result<WebSocketStream<TransportStream>> {
    let ws_url = endpoint.ws_url(path);
    let (stream, _host_header) = connect_transport(endpoint).await?;

    let mut req = ws_url.as_str().into_client_request()?;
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

/// Open both `video` and `ctrl` relay WebSocket channels for a desktop session.
pub async fn connect_relay_session(
    endpoint: &ServerEndpoint,
    session_id: &str,
    session_token: &str,
    role: &str,
) -> Result<DualSessionTransport> {
    connect_relay_session_for_mode(
        endpoint,
        session_id,
        session_token,
        role,
        relaydesk_proto::SessionMode::Desktop,
    )
    .await
}

/// Open relay WebSocket channel(s) for `mode` (`video + ctrl` for Desktop, `ctrl`-only otherwise).
pub async fn connect_relay_session_for_mode(
    endpoint: &ServerEndpoint,
    session_id: &str,
    session_token: &str,
    role: &str,
    mode: relaydesk_proto::SessionMode,
) -> Result<DualSessionTransport> {
    let ctrl_path = format!(
        "/ws/session/{session_id}?role={role}&ch={}&token={session_token}",
        channel_str(SessionChannel::Ctrl)
    );
    if !mode.uses_video() {
        let ctrl_ws = connect_ws_endpoint(endpoint, &ctrl_path, None).await?;
        return Ok(DualSessionTransport {
            kind: TransportKind::RelayWss,
            mode,
            video: None,
            ctrl: FrameChannel::from_ws(ctrl_ws),
        });
    }

    let video_path = format!(
        "/ws/session/{session_id}?role={role}&ch={}&token={session_token}",
        channel_str(SessionChannel::Video)
    );
    let (video_ws, ctrl_ws) = tokio::try_join!(
        connect_ws_endpoint(endpoint, &video_path, None),
        connect_ws_endpoint(endpoint, &ctrl_path, None),
    )?;

    Ok(DualSessionTransport {
        kind: TransportKind::RelayWss,
        mode,
        video: Some(FrameChannel::from_ws(video_ws)),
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
            ..Default::default()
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

    #[test]
    fn sha256_pin_parser_accepts_hex_colons_and_prefix() {
        let sample = b"relaydesk-cert-der";
        let hex = cert_der_sha256_hex(sample);
        assert_eq!(hex.len(), 64);

        let a = parse_sha256_pin(&hex).unwrap();
        let colon_upper = format!(
            "SHA256:{}",
            hex.to_ascii_uppercase()
                .as_bytes()
                .chunks(2)
                .map(|c| std::str::from_utf8(c).unwrap())
                .collect::<Vec<_>>()
                .join(":")
        );
        let b = parse_sha256_pin(&colon_upper).unwrap();
        assert_eq!(a, b);
        assert!(parse_sha256_pin("abcd").is_err());
        assert!(parse_sha256_pin(&"z".repeat(64)).is_err());
    }

    #[test]
    fn tls_config_cache_shares_identical_policy_and_isolates_verification_modes() {
        let ep_public_1 = ServerEndpoint {
            host: "a.example.com".into(),
            use_tls: true,
            ..Default::default()
        };
        let ep_public_2 = ServerEndpoint {
            host: "b.example.com".into(),
            use_tls: true,
            ..Default::default()
        };
        let ep_insecure = ServerEndpoint {
            host: "a.example.com".into(),
            use_tls: true,
            tls_sni_override: Some("www.microsoft.com".into()),
            ..Default::default()
        };
        let ep_insecure_other_host = ServerEndpoint {
            host: "b.example.com".into(),
            use_tls: true,
            tls_sni_override: Some("www.microsoft.com".into()),
            ..Default::default()
        };
        let ep_pinned_a = ServerEndpoint {
            host: "a.example.com".into(),
            use_tls: true,
            tls_cert_sha256: Some(cert_der_sha256_hex(b"cert-a")),
            ..Default::default()
        };
        let ep_pinned_b = ServerEndpoint {
            host: "a.example.com".into(),
            use_tls: true,
            tls_cert_sha256: Some(cert_der_sha256_hex(b"cert-b")),
            ..Default::default()
        };

        let c_pub_1 = get_or_create_tls_config(&ep_public_1).unwrap();
        let c_pub_2 = get_or_create_tls_config(&ep_public_2).unwrap();
        let c_insec_1 = get_or_create_tls_config(&ep_insecure).unwrap();
        let c_insec_2 = get_or_create_tls_config(&ep_insecure).unwrap();
        let c_insec_other = get_or_create_tls_config(&ep_insecure_other_host).unwrap();
        let c_pin_a = get_or_create_tls_config(&ep_pinned_a).unwrap();
        let c_pin_b = get_or_create_tls_config(&ep_pinned_b).unwrap();

        assert!(Arc::ptr_eq(&c_pub_1, &c_pub_2));
        assert!(Arc::ptr_eq(&c_insec_1, &c_insec_2));
        assert!(!Arc::ptr_eq(&c_insec_1, &c_insec_other));
        assert!(!Arc::ptr_eq(&c_pub_1, &c_insec_1));
        assert!(!Arc::ptr_eq(&c_pub_1, &c_pin_a));
        assert!(!Arc::ptr_eq(&c_insec_1, &c_pin_a));
        assert!(!Arc::ptr_eq(&c_pin_a, &c_pin_b));
    }
}
