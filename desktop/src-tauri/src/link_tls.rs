//! Pinned TLS 1.3 for the desktop side of Lynko.
//!
//! Every desktop gets a persistent self-signed ECDSA P-256 identity stored in
//! the app config directory. Pairing and the control link require TLS 1.3 and
//! verify the phone's certificate against the SPKI SHA-256 pin recorded at
//! pairing time (`Device::fingerprint`). A missing pin is never silently
//! accepted for an already-paired phone: the user must pair again.

use base64::Engine;
use lynko_core::{pairing_security_code, PairRequest, PairResponse, PAIR_PORT};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const IDENTITY_FILE: &str = "identity.json";
const SERVER_NAME: &str = "lynko.invalid";

#[derive(Clone)]
pub struct DesktopIdentity {
    pub cert_der: Vec<u8>,
    pub key_pkcs8: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    version: u32,
    cert_der: String,
    key_pkcs8: String,
}

/// Load the desktop TLS identity, generating and persisting one on first run.
pub fn load_or_create_identity(app: &AppHandle) -> Result<DesktopIdentity, String> {
    let path = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("config dir: {e}"))?
        .join(IDENTITY_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(stored) = serde_json::from_str::<StoredIdentity>(&text) {
            let engine = base64::engine::general_purpose::STANDARD;
            if let (Ok(cert), Ok(key)) = (
                engine.decode(stored.cert_der.trim()),
                engine.decode(stored.key_pkcs8.trim()),
            ) {
                if let Ok(fingerprint) = lynko_core::spki_sha256(&cert) {
                    if !key.is_empty() {
                        return Ok(DesktopIdentity { cert_der: cert, key_pkcs8: key, fingerprint });
                    }
                }
            }
        }
    }

    let generated = lynko_core::LocalIdentity::generate()?;
    let fingerprint = generated.fingerprint();
    let stored = StoredIdentity {
        version: 1,
        cert_der: base64::engine::general_purpose::STANDARD.encode(&generated.cert_der),
        key_pkcs8: base64::engine::general_purpose::STANDARD.encode(&generated.key_pkcs8),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&stored).map_err(|e| e.to_string())?)
        .map_err(|e| format!("save TLS identity: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(DesktopIdentity { cert_der: generated.cert_der, key_pkcs8: generated.key_pkcs8, fingerprint })
}

/// Server certificate verifier that enforces the pinned phone fingerprint.
/// When `expected` is `None` (first pairing) the observed fingerprint is
/// recorded so the caller can display the security code and pin it on success.
#[derive(Debug)]
struct PinnedServerVerifier {
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let fp = lynko_core::spki_sha256(end_entity.as_ref())
            .map_err(|e| TlsError::General(format!("bad phone certificate: {e}")))?;
        *self.seen.lock().unwrap() = Some(fp.clone());
        if let Some(expected) = &self.expected {
            if !expected.eq_ignore_ascii_case(&fp) {
                return Err(TlsError::General(format!(
                    "phone certificate pin mismatch (expected {expected}, got {fp})"
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.3 is required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a rustls client config limited to TLS 1.3 with our client
/// certificate and the pinned (or recording) server verifier.
pub fn client_config(
    identity: &DesktopIdentity,
    expected_fp: Option<&str>,
) -> Result<(Arc<rustls::ClientConfig>, Arc<Mutex<Option<String>>>), String> {
    let seen = Arc::new(Mutex::new(None));
    let verifier = PinnedServerVerifier {
        expected: expected_fp.map(|s| s.to_string()),
        seen: seen.clone(),
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8.clone()));
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS 1.3 config: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| format!("client certificate: {e}"))?;
    Ok((Arc::new(config), seen))
}

pub struct PairingProbe {
    pub ready: bool,
    pub server_fp: String,
    pub security_code: String,
}

/// GET /pair over TLS 1.3 to check the phone is listening and fetch the
/// security code shown on the phone. No PIN is sent, so this cannot pair.
pub async fn probe_pairing(
    address: &str,
    identity: &DesktopIdentity,
) -> Result<PairingProbe, String> {
    let (value, fp) =
        https_json(address, PAIR_PORT, "GET", "/pair", None, None, identity).await?;
    let ready = value["ok"] == false && value["error"] == "bad pin";
    Ok(PairingProbe {
        ready,
        security_code: pairing_security_code(&fp),
        server_fp: fp,
    })
}

/// POST /pair over TLS 1.3. Returns the parsed response and the fingerprint
/// of the certificate actually presented on the wire.
pub async fn post_pair(
    address: &str,
    req: &PairRequest,
    identity: &DesktopIdentity,
) -> Result<(PairResponse, String), String> {
    let body = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    let (value, fp) =
        https_json(address, PAIR_PORT, "POST", "/pair", Some(body), None, identity).await?;
    let response: PairResponse = serde_json::from_value(value)
        .map_err(|e| format!("invalid pairing response: {e}"))?;
    if !response.fingerprint.is_empty() && !response.fingerprint.eq_ignore_ascii_case(&fp) {
        return Err("phone certificate does not match the pairing response".into());
    }
    Ok((response, fp))
}

/// Minimal HTTPS/1.1 JSON client over the pinned rustls connector. Used only
/// for the two pairing endpoints; downloads and GitHub calls keep reqwest.
async fn https_json(
    address: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    expected_fp: Option<&str>,
    identity: &DesktopIdentity,
) -> Result<(serde_json::Value, String), String> {
    let (config, seen) = client_config(identity, expected_fp)?;
    let tcp = tokio::time::timeout(
        Duration::from_secs(4),
        TcpStream::connect((address, port)),
    )
    .await
    .map_err(|_| "phone unreachable (timeout)".to_string())?
    .map_err(|e| format!("phone unreachable: {e}"))?;
    let connector = TlsConnector::from(config);
    let server_name = ServerName::try_from(SERVER_NAME).map_err(|e| e.to_string())?;
    let mut tls = tokio::time::timeout(Duration::from_secs(6), connector.connect(server_name, tcp))
        .await
        .map_err(|_| "TLS handshake timed out".to_string())?
        .map_err(|e| format!("TLS handshake failed: {e}"))?;

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}:{port}\r\nConnection: close\r\nAccept: application/json\r\n",
        crate::ws_host(address)
    );
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str(&format!(
        "Content-Length: {}\r\n\r\n",
        body.as_ref().map(|b| b.len()).unwrap_or(0)
    ));
    let mut payload = request.into_bytes();
    if let Some(b) = body {
        payload.extend_from_slice(&b);
    }
    tokio::time::timeout(Duration::from_secs(4), tls.write_all(&payload))
        .await
        .map_err(|_| "TLS write timed out".to_string())?
        .map_err(|e| format!("send request: {e}"))?;

    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let parsed = loop {
        let n = tokio::time::timeout(Duration::from_secs(6), tls.read(&mut tmp))
            .await
            .map_err(|_| "phone response timed out".to_string())?
            .map_err(|e| format!("read response: {e}"))?;
        if n == 0 {
            return Err("phone closed the connection before responding".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 256 * 1024 {
            return Err("pairing response too large".into());
        }
        if let Some(complete) = parse_http_response(&buf)? {
            break complete;
        }
    };
    let (status, body) = parsed;
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid JSON from phone (HTTP {status}): {e}"))?;
    let fp = seen
        .lock()
        .unwrap()
        .clone()
        .ok_or("phone certificate was not observed")?;
    Ok((value, fp))
}

/// Parse a complete HTTP/1.1 response with Content-Length. Returns status and
/// body, or None when headers/body are still incomplete.
fn parse_http_response(buf: &[u8]) -> Result<Option<(u16, Vec<u8>)>, String> {
    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| "non-UTF-8 HTTP response headers")?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("malformed HTTP status line")?;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| "invalid Content-Length")?,
                );
            }
            if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                return Err("unexpected chunked pairing response".into());
            }
        }
    }
    let len = content_length.ok_or("pairing response has no Content-Length")?;
    if len > 256 * 1024 {
        return Err("pairing response too large".into());
    }
    let body_start = head_end + 4;
    if buf.len() < body_start + len {
        return Ok(None);
    }
    Ok(Some((status, buf[body_start..body_start + len].to_vec())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_response_parser_handles_partial_and_full() {
        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{";
        assert!(parse_http_response(partial).unwrap().is_none());
        let full = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}extra";
        let (status, body) = parse_http_response(full).unwrap().unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{}");
        assert!(parse_http_response(b"garbage").unwrap().is_none());
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .is_err());
    }
}
