use crate::db::Db;
use anyhow::{Context, Result, anyhow, bail};
use axum::{Router, extract::ConnectInfo};
use hyper_util::rt::TokioIo;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::Service;
use tracing::{debug, info, warn};

const META_TLS_CERT_PEM: &str = "tls_self_signed_cert_pem";
const META_TLS_KEY_PEM: &str = "tls_self_signed_key_pem";

/// Loaded TLS acceptor and the leaf certificate's SHA-256 fingerprint (for client pinning).
#[derive(Clone)]
pub struct ServerTlsMaterial {
    pub acceptor: TlsAcceptor,
    pub sha256_hex: String,
    pub sha256_colon: String,
}

/// Load a persisted self-signed ECDSA P-256 certificate from SQLite `meta`, or generate and
/// persist one on first startup. Because the acceptor uses `with_single_cert`, it accepts
/// **any** TLS ClientHello SNI (including disguised domains like `www.microsoft.com`),
/// matching `wstunnel server wss://[::]:443` ergonomics while keeping the fingerprint stable
/// across restarts.
pub fn load_or_create_self_signed(db: &Db) -> Result<ServerTlsMaterial> {
    if let (Some(cert_pem), Some(key_pem)) = (
        db.get_meta(META_TLS_CERT_PEM)?,
        db.get_meta(META_TLS_KEY_PEM)?,
    ) {
        if let Ok(mat) = build_from_pem_bytes(cert_pem.as_bytes(), key_pem.as_bytes()) {
            return Ok(mat);
        }
        warn!("stored self-signed TLS certificate could not be parsed; regenerating");
    }

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate ECDSA P-256 keypair")?;
    let mut params = CertificateParams::new(Vec::<String>::new())
        .context("failed to build self-signed cert params")?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "localhost");
    params.distinguished_name = dn;
    let cert = params
        .self_signed(&key_pair)
        .context("failed to sign self-signed TLS certificate")?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    db.set_meta(META_TLS_CERT_PEM, &cert_pem)?;
    db.set_meta(META_TLS_KEY_PEM, &key_pem)?;
    info!("generated and persisted new self-signed TLS certificate in SQLite");

    build_from_pem_bytes(cert_pem.as_bytes(), key_pem.as_bytes())
}

/// Load a PEM certificate chain and private key from disk (`--tls-cert` + `--tls-key`).
pub fn load_from_pem_files(cert_path: &Path, key_path: &Path) -> Result<ServerTlsMaterial> {
    let cert_bytes = std::fs::read(cert_path)
        .with_context(|| format!("failed to read TLS cert file {}", cert_path.display()))?;
    let key_bytes = std::fs::read(key_path)
        .with_context(|| format!("failed to read TLS key file {}", key_path.display()))?;
    build_from_pem_bytes(&cert_bytes, &key_bytes)
}

fn build_from_pem_bytes(cert_pem: &[u8], key_pem: &[u8]) -> Result<ServerTlsMaterial> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to parse PEM certificate chain")?;
    if certs.is_empty() {
        bail!("no CERTIFICATE block found in PEM");
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| anyhow!("failed to parse PEM private key: {e}"))?;

    let (sha256_hex, sha256_colon) = format_cert_sha256(certs[0].as_ref());

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("invalid server TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid TLS certificate or private key")?;
    // WebSocket upgrade runs over HTTP/1.1; advertising http/1.1 avoids h2 upgrade mismatch.
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(ServerTlsMaterial {
        acceptor: TlsAcceptor::from(Arc::new(cfg)),
        sha256_hex,
        sha256_colon,
    })
}

fn format_cert_sha256(der: &[u8]) -> (String, String) {
    use std::fmt::Write;
    let digest = ring::digest::digest(&ring::digest::SHA256, der);
    let mut hex = String::with_capacity(64);
    let mut colon = String::with_capacity(95);
    for (idx, b) in digest.as_ref().iter().enumerate() {
        let _ = write!(&mut hex, "{b:02x}");
        if idx > 0 {
            colon.push(':');
        }
        let _ = write!(&mut colon, "{b:02X}");
    }
    (hex, colon)
}

/// Serve an Axum [`Router`] directly over `tokio-rustls` TLS with full HTTP/1.1 WebSocket upgrades
/// and graceful shutdown.
pub async fn serve_tls<F>(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    loop {
        let (tcp, peer_addr) = tokio::select! {
            _ = &mut shutdown => break,
            res = listener.accept() => match res {
                Ok(pair) => pair,
                Err(e) => {
                    warn!(error = %e, "TLS accept error");
                    continue;
                }
            }
        };
        let _ = tcp.set_nodelay(true);
        let acceptor = acceptor.clone();
        let router = app.clone();

        tokio::spawn(async move {
            let tls_stream = match acceptor.accept(tcp).await {
                Ok(s) => s,
                Err(e) => {
                    debug!(%peer_addr, error = %e, "TLS handshake failed");
                    return;
                }
            };

            let io = TokioIo::new(tls_stream);
            let hyper_svc = hyper::service::service_fn(
                move |mut req: hyper::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(peer_addr));
                    let mut svc = router.clone();
                    async move { svc.call(req).await }
                },
            );

            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, hyper_svc)
                .with_upgrades()
                .await
            {
                debug!(%peer_addr, error = %e, "TLS HTTP connection ended");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_signed_cert_persists_stable_sha256_fingerprint_in_sqlite() {
        let db = Db::open_in_memory().unwrap();
        let first = load_or_create_self_signed(&db).unwrap();
        assert_eq!(first.sha256_hex.len(), 64);
        assert_eq!(first.sha256_colon.len(), 95);

        let second = load_or_create_self_signed(&db).unwrap();
        assert_eq!(first.sha256_hex, second.sha256_hex);
        assert_eq!(first.sha256_colon, second.sha256_colon);
    }
}
