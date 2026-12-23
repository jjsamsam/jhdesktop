#![forbid(unsafe_code)]

use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::ClientError;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SHA256_HEX_LEN: usize = 64;
const SHA256_BYTES_LEN: usize = 32;

/// Installs the `aws-lc-rs` rustls crypto provider as the process default (idempotent).
pub fn install_default_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Builds a `rustls::ClientConfig` using the `aws-lc-rs` provider.
///
/// - When `pinned_fingerprint_sha256` is `None`, standard WebPKI validation (`webpki-roots`) is used.
/// - When `Some(expected_hex)`, strictly pins the server leaf DER certificate SHA-256 fingerprint
///   (64 lowercase hex characters), comparing in constant time and verifying TLS 1.2/1.3 handshake
///   signatures.
pub fn build_rustls_client_config(
    pinned_fingerprint_sha256: Option<&str>,
) -> Result<Arc<ClientConfig>, ClientError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());

    let mut config = match pinned_fingerprint_sha256 {
        None => {
            let mut root_store = RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| ClientError::Tls(format!("failed to configure TLS versions: {err}")))?
                .with_root_certificates(root_store)
                .with_no_client_auth()
        }
        Some(expected_hex) => {
            let expected_bytes = validate_sha256_pin(expected_hex)?;
            let verifier = PinnedCertVerifier {
                expected_hex: expected_hex.to_owned(),
                expected_bytes,
                supported_algs: provider.signature_verification_algorithms,
            };
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| ClientError::Tls(format!("failed to configure TLS versions: {err}")))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        }
    };

    // Match jhdesk-host's ALPN advertisement so HTTP/1.1 and WebSocket upgrades agree.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Performs a probe-only TLS handshake to read the server's leaf DER certificate SHA-256
/// fingerprint (lowercase hex) for first-time LAN/IP trust confirmation prompts.
///
/// Handshake signatures are still verified so the peer proves possession of the private key
/// corresponding to the reported certificate.
pub async fn probe_server_fingerprint(address: &str, port: u16) -> Result<String, ClientError> {
    let clean_addr = normalize_address(address)?;
    if port == 0 {
        return Err(ClientError::Config("port must be greater than 0".to_owned()));
    }
    let server_name = server_name_for_address(clean_addr)?;

    let observed = Arc::new(Mutex::new(None));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = ProbeCertVerifier {
        observed: Arc::clone(&observed),
        supported_algs: provider.signature_verification_algorithms,
    };

    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| ClientError::Tls(format!("failed to configure TLS versions: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let connector = TlsConnector::from(Arc::new(config));
    let connect_result = timeout(PROBE_TIMEOUT, async {
        let tcp = TcpStream::connect((clean_addr, port))
            .await
            .map_err(|err| ClientError::Io(format!("failed to connect to {clean_addr}:{port}: {err}")))?;
        let _tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(map_io_or_rustls_error)?;
        Ok::<(), ClientError>(())
    })
    .await;

    match connect_result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err(ClientError::Tls("TLS fingerprint probe timed out".to_owned())),
    }

    let guard = observed
        .lock()
        .map_err(|_| ClientError::Tls("probe verifier state poisoned".to_owned()))?;
    guard
        .clone()
        .ok_or_else(|| ClientError::Tls("server did not present a leaf certificate".to_owned()))
}

/// Maps a `std::io::Error` (potentially wrapping a `rustls::Error` from `tokio-rustls`) into a
/// `ClientError`, preserving structured `CertificateMismatch` errors.
pub fn map_io_or_rustls_error(err: std::io::Error) -> ClientError {
    if let Some(rustls_err) = err.get_ref().and_then(|inner| inner.downcast_ref::<RustlsError>()) {
        return map_rustls_error(rustls_err);
    }
    ClientError::Tls(err.to_string())
}

pub(crate) fn map_rustls_error(err: &RustlsError) -> ClientError {
    if let RustlsError::InvalidCertificate(CertificateError::Other(other)) = err {
        if let Some(mismatch) = other.0.downcast_ref::<PinMismatchError>() {
            return ClientError::CertificateMismatch {
                // Clone required because we only have a shared reference to the boxed error.
                expected: mismatch.expected.clone(),
                actual: mismatch.actual.clone(),
            };
        }
    }
    ClientError::Tls(err.to_string())
}

pub(crate) fn normalize_address(address: &str) -> Result<&str, ClientError> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config("host address must not be empty".to_owned()));
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || matches!(c, '/' | '?' | '#' | '@'))
    {
        return Err(ClientError::Config(
            "host address contains invalid characters".to_owned(),
        ));
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.is_empty() {
        return Err(ClientError::Config("host address must not be empty".to_owned()));
    }
    Ok(unbracketed)
}

pub(crate) fn server_name_for_address(clean_addr: &str) -> Result<ServerName<'static>, ClientError> {
    ServerName::try_from(clean_addr.to_owned())
        .map_err(|_| ClientError::Config(format!("invalid TLS server name: {clean_addr}")))
}

pub(crate) fn format_authority(clean_addr: &str, port: u16) -> String {
    match clean_addr.parse::<IpAddr>() {
        Ok(IpAddr::V6(_)) => format!("[{clean_addr}]:{port}"),
        _ => format!("{clean_addr}:{port}"),
    }
}

fn validate_sha256_pin(expected_hex: &str) -> Result<[u8; SHA256_BYTES_LEN], ClientError> {
    if expected_hex.len() != SHA256_HEX_LEN
        || !expected_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ClientError::Config(
            "tls fingerprint pin must be exactly 64 lowercase hex characters".to_owned(),
        ));
    }
    let mut bytes = [0u8; SHA256_BYTES_LEN];
    hex::decode_to_slice(expected_hex, &mut bytes).map_err(|err| {
        ClientError::Config(format!("invalid tls fingerprint pin hex encoding: {err}"))
    })?;
    Ok(bytes)
}

#[derive(Debug)]
struct PinMismatchError {
    expected: String,
    actual: String,
}

impl fmt::Display for PinMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "certificate fingerprint mismatch: expected {}, actual {}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for PinMismatchError {}

struct PinnedCertVerifier {
    expected_hex: String,
    expected_bytes: [u8; SHA256_BYTES_LEN],
    supported_algs: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for PinnedCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedCertVerifier")
            .field("expected_hex", &self.expected_hex)
            .finish()
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual_digest = Sha256::digest(end_entity.as_ref());
        if self.expected_bytes.ct_eq(actual_digest.as_slice()).unwrap_u8() == 1 {
            return Ok(ServerCertVerified::assertion());
        }
        Err(RustlsError::InvalidCertificate(CertificateError::Other(
            OtherError(Arc::new(PinMismatchError {
                // Clone required to attach expected fingerprint to the returned error value.
                expected: self.expected_hex.clone(),
                actual: hex::encode(actual_digest),
            })),
        )))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

struct ProbeCertVerifier {
    observed: Arc<Mutex<Option<String>>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for ProbeCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeCertVerifier").finish()
    }
}

impl ServerCertVerifier for ProbeCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let fingerprint = hex::encode(Sha256::digest(end_entity.as_ref()));
        let mut slot = self.observed.lock().map_err(|_| {
            RustlsError::General("probe verifier state lock poisoned".to_owned())
        })?;
        *slot = Some(fingerprint);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}
