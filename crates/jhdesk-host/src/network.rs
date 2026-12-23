#![forbid(unsafe_code)]

use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum_server::tls_rustls::RustlsConfig;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::extensions::GeneralName;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::{ASN1Time, X509Certificate};

use crate::config::{atomic_write_file, random_hex_nonce};
use crate::HostError;

pub const TAILSCALE_CERT_RENEW_DAYS: i64 = 14;

const SELF_SIGNED_VALID_DAYS: i64 = 365;
const CLOCK_SKEW_HOURS: i64 = 1;
const TAILSCALE_CERT_FILE: &str = "tailscale.crt";
const TAILSCALE_KEY_FILE: &str = "tailscale.key";
const SELF_SIGNED_CERT_FILE: &str = "self-signed.crt";
const SELF_SIGNED_KEY_FILE: &str = "self-signed.key";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleIdentity {
    pub fqdn: Option<String>,
    pub ipv4: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct TlsMaterial {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    pub sha256_fingerprint: String,
    pub is_tailscale_trusted: bool,
}

impl fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsMaterial")
            .field("cert_pem_len", &self.cert_pem.len())
            .field("key_pem", &format_args!("<redacted: {} bytes>", self.key_pem.len()))
            .field("sha256_fingerprint", &self.sha256_fingerprint)
            .field("is_tailscale_trusted", &self.is_tailscale_trusted)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct TailscaleStatusJson {
    #[serde(rename = "Self")]
    self_node: Option<TailscaleSelfJson>,
}

#[derive(Debug, Deserialize)]
struct TailscaleSelfJson {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
}

pub fn parse_tailscale_status(json: &str) -> Result<TailscaleIdentity, HostError> {
    let status: TailscaleStatusJson = serde_json::from_str(json)
        .map_err(|err| HostError::Network(format!("invalid tailscale status json: {err}")))?;

    let Some(self_node) = status.self_node else {
        return Ok(TailscaleIdentity {
            fqdn: None,
            ipv4: None,
        });
    };

    let trimmed_dns = self_node.dns_name.trim().trim_end_matches('.');
    let fqdn = if trimmed_dns.is_empty() {
        None
    } else {
        Some(trimmed_dns.to_owned())
    };

    let ipv4 = self_node.tailscale_ips.iter().find_map(|raw| {
        raw.trim()
            .parse::<Ipv4Addr>()
            .ok()
            .map(|addr| addr.to_string())
    });

    Ok(TailscaleIdentity { fqdn, ipv4 })
}

pub fn discover_tailscale_identity() -> Result<TailscaleIdentity, HostError> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .map_err(|err| HostError::Network(format!("failed to invoke tailscale CLI: {err}")))?;

    if !output.status.success() {
        return Err(HostError::Network(format!(
            "tailscale status exited with status {}",
            output.status
        )));
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|err| HostError::Network(format!("tailscale status output is not UTF-8: {err}")))?;
    parse_tailscale_status(&stdout)
}

pub fn cert_sha256_fingerprint(cert_pem: &[u8]) -> Result<String, HostError> {
    let (_, parsed_pem) = parse_x509_pem(cert_pem)
        .map_err(|err| HostError::Tls(format!("failed to parse leaf certificate PEM: {err}")))?;
    Ok(hex::encode(Sha256::digest(&parsed_pem.contents)))
}

pub fn install_default_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

pub fn build_rustls_server_config(tls: &TlsMaterial) -> Result<RustlsConfig, HostError> {
    let server_config = build_raw_server_config(&tls.cert_pem, &tls.key_pem)?;
    Ok(RustlsConfig::from_config(Arc::new(server_config)))
}

enum CachedTailscaleCert {
    Fresh(TlsMaterial),
    NeedsRenewal(TlsMaterial),
}

pub fn load_or_provision_tls(
    identity: &TailscaleIdentity,
    cert_dir: &Path,
) -> Result<TlsMaterial, HostError> {
    fs::create_dir_all(cert_dir).map_err(|err| HostError::Io(err.to_string()))?;

    if let Some(fqdn) = identity.fqdn.as_deref() {
        let cert_path = cert_dir.join(TAILSCALE_CERT_FILE);
        let key_path = cert_dir.join(TAILSCALE_KEY_FILE);
        let cached = try_load_cached_tailscale_cert(&cert_path, &key_path, fqdn);
        let unexpired_fallback = match cached {
            Some(CachedTailscaleCert::Fresh(material)) => return Ok(material),
            Some(CachedTailscaleCert::NeedsRenewal(material)) => Some(material),
            None => None,
        };

        match provision_tailscale_cert(fqdn, cert_dir, &cert_path, &key_path) {
            Ok(material) => return Ok(material),
            Err(err) => {
                if let Some(material) = unexpired_fallback {
                    tracing::warn!(
                        fqdn = %fqdn,
                        error = %err,
                        "failed to renew expiring Tailscale TLS certificate; continuing with unexpired cached certificate"
                    );
                    return Ok(material);
                }
                tracing::warn!(
                    fqdn = %fqdn,
                    error = %err,
                    "falling back to self-signed TLS certificate"
                );
            }
        }
    }

    let cert_path = cert_dir.join(SELF_SIGNED_CERT_FILE);
    let key_path = cert_dir.join(SELF_SIGNED_KEY_FILE);
    if let Some(material) = try_load_cached_self_signed(&cert_path, &key_path, identity) {
        return Ok(material);
    }

    generate_and_persist_self_signed(identity, &cert_path, &key_path)
}

fn try_load_cached_tailscale_cert(
    cert_path: &Path,
    key_path: &Path,
    fqdn: &str,
) -> Option<CachedTailscaleCert> {
    let cert_pem = fs::read(cert_path).ok()?;
    let key_pem = fs::read(key_path).ok()?;
    let (fingerprint, needs_renewal) = check_tailscale_material(&cert_pem, &key_pem, fqdn).ok()?;
    let material = TlsMaterial {
        cert_pem,
        key_pem,
        sha256_fingerprint: fingerprint,
        is_tailscale_trusted: true,
    };
    if needs_renewal {
        Some(CachedTailscaleCert::NeedsRenewal(material))
    } else {
        Some(CachedTailscaleCert::Fresh(material))
    }
}

fn provision_tailscale_cert(
    fqdn: &str,
    cert_dir: &Path,
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsMaterial, HostError> {
    if !is_safe_hostname(fqdn) {
        return Err(HostError::Tls(format!(
            "refusing to invoke tailscale cert with invalid hostname: {fqdn}"
        )));
    }

    let nonce = random_hex_nonce();
    let tmp_cert = cert_dir.join(format!("{TAILSCALE_CERT_FILE}.cli.{nonce}"));
    let tmp_key = cert_dir.join(format!("{TAILSCALE_KEY_FILE}.cli.{nonce}"));

    let output = Command::new("tailscale")
        .arg("cert")
        .arg("--cert-file")
        .arg(&tmp_cert)
        .arg("--key-file")
        .arg(&tmp_key)
        .arg(fqdn)
        .output();

    let result = (|| -> Result<TlsMaterial, HostError> {
        let output = output
            .map_err(|err| HostError::Tls(format!("failed to execute tailscale cert: {err}")))?;
        if !output.status.success() {
            return Err(HostError::Tls(format!(
                "tailscale cert exited with status {}",
                output.status
            )));
        }

        let cert_pem = fs::read(&tmp_cert).map_err(|err| HostError::Io(err.to_string()))?;
        let key_pem = fs::read(&tmp_key).map_err(|err| HostError::Io(err.to_string()))?;
        let (sha256_fingerprint, _) = check_tailscale_material(&cert_pem, &key_pem, fqdn)?;

        atomic_write_file(cert_path, &cert_pem, 0o644)?;
        atomic_write_file(key_path, &key_pem, 0o600)?;

        Ok(TlsMaterial {
            cert_pem,
            key_pem,
            sha256_fingerprint,
            is_tailscale_trusted: true,
        })
    })();

    let _ = fs::remove_file(&tmp_cert);
    let _ = fs::remove_file(&tmp_key);
    result
}

fn check_tailscale_material(
    cert_pem: &[u8],
    key_pem: &[u8],
    fqdn: &str,
) -> Result<(String, bool), HostError> {
    let (_, parsed_pem) = parse_x509_pem(cert_pem)
        .map_err(|err| HostError::Tls(format!("invalid certificate PEM: {err}")))?;
    let cert = parsed_pem
        .parse_x509()
        .map_err(|err| HostError::Tls(format!("invalid X.509 certificate: {err}")))?;

    let remaining = ensure_cert_currently_valid(&cert)?;
    if !cert_covers_dns(&cert, fqdn) {
        return Err(HostError::Tls(format!(
            "cached certificate does not cover hostname {fqdn}"
        )));
    }
    let _ = build_raw_server_config(cert_pem, key_pem)?;
    let needs_renewal = remaining < Duration::days(TAILSCALE_CERT_RENEW_DAYS);
    Ok((hex::encode(Sha256::digest(&parsed_pem.contents)), needs_renewal))
}

fn try_load_cached_self_signed(
    cert_path: &Path,
    key_path: &Path,
    identity: &TailscaleIdentity,
) -> Option<TlsMaterial> {
    let cert_pem = fs::read(cert_path).ok()?;
    let key_pem = fs::read(key_path).ok()?;
    let (_, parsed_pem) = parse_x509_pem(&cert_pem).ok()?;
    let cert = parsed_pem.parse_x509().ok()?;

    let remaining = ensure_cert_currently_valid(&cert).ok()?;
    if remaining < Duration::days(TAILSCALE_CERT_RENEW_DAYS) {
        return None;
    }
    if !cert_covers_self_signed_identity(&cert, identity) {
        return None;
    }
    build_raw_server_config(&cert_pem, &key_pem).ok()?;

    Some(TlsMaterial {
        cert_pem,
        key_pem,
        sha256_fingerprint: hex::encode(Sha256::digest(&parsed_pem.contents)),
        is_tailscale_trusted: false,
    })
}

fn generate_and_persist_self_signed(
    identity: &TailscaleIdentity,
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsMaterial, HostError> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|err| HostError::Tls(format!("failed to generate ECDSA P-256 key: {err}")))?;

    let mut params = CertificateParams::new(Vec::new())
        .map_err(|err| HostError::Tls(format!("failed to initialize cert params: {err}")))?;

    let mut sans = vec![
        SanType::DnsName(
            "localhost"
                .try_into()
                .map_err(|err| HostError::Tls(format!("invalid localhost DNS SAN: {err}")))?,
        ),
        SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    ];

    if let Some(fqdn) = identity.fqdn.as_deref() {
        if !fqdn.eq_ignore_ascii_case("localhost") {
            let ia5 = fqdn
                .try_into()
                .map_err(|err| HostError::Tls(format!("invalid DNS SAN {fqdn}: {err}")))?;
            sans.push(SanType::DnsName(ia5));
        }
    }

    if let Some(ipv4_str) = identity.ipv4.as_deref() {
        if let Ok(ip) = ipv4_str.parse::<IpAddr>() {
            if ip != IpAddr::V4(Ipv4Addr::LOCALHOST) {
                sans.push(SanType::IpAddress(ip));
            }
        }
    }

    params.subject_alt_names = sans;

    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        identity.fqdn.as_deref().unwrap_or("jhdesk-host"),
    );
    params.distinguished_name = dn;

    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::hours(CLOCK_SKEW_HOURS);
    params.not_after = now + Duration::days(SELF_SIGNED_VALID_DAYS);

    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| HostError::Tls(format!("failed to self-sign certificate: {err}")))?;

    let cert_pem = cert.pem().into_bytes();
    let key_pem = key_pair.serialize_pem().into_bytes();
    let sha256_fingerprint = cert_sha256_fingerprint(&cert_pem)?;

    atomic_write_file(cert_path, &cert_pem, 0o644)?;
    atomic_write_file(key_path, &key_pem, 0o600)?;

    Ok(TlsMaterial {
        cert_pem,
        key_pem,
        sha256_fingerprint,
        is_tailscale_trusted: false,
    })
}

fn ensure_cert_currently_valid(cert: &X509Certificate<'_>) -> Result<Duration, HostError> {
    let validity = cert.validity();
    let now = ASN1Time::now();
    if !validity.is_valid_at(now) {
        return Err(HostError::Tls("certificate is not currently valid".to_owned()));
    }
    let Some(remaining) = validity.time_to_expiration() else {
        return Err(HostError::Tls("certificate has expired".to_owned()));
    };
    if remaining <= Duration::ZERO {
        return Err(HostError::Tls("certificate has expired".to_owned()));
    }
    Ok(remaining)
}

fn cert_covers_self_signed_identity(
    cert: &X509Certificate<'_>,
    identity: &TailscaleIdentity,
) -> bool {
    if !cert_covers_dns(cert, "localhost") || !cert_covers_ip(cert, IpAddr::V4(Ipv4Addr::LOCALHOST)) {
        return false;
    }
    if let Some(fqdn) = identity.fqdn.as_deref() {
        if !cert_covers_dns(cert, fqdn) {
            return false;
        }
    }
    if let Some(ipv4_str) = identity.ipv4.as_deref() {
        if let Ok(ip) = ipv4_str.parse::<IpAddr>() {
            if !cert_covers_ip(cert, ip) {
                return false;
            }
        }
    }
    true
}

fn cert_covers_dns(cert: &X509Certificate<'_>, expected_dns: &str) -> bool {
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let GeneralName::DNSName(dns) = name {
                if dns.eq_ignore_ascii_case(expected_dns) {
                    return true;
                }
            }
        }
        return false;
    }
    cert.subject()
        .iter_common_name()
        .filter_map(|cn| cn.as_str().ok())
        .any(|cn| cn.eq_ignore_ascii_case(expected_dns))
}

fn cert_covers_ip(cert: &X509Certificate<'_>, expected_ip: IpAddr) -> bool {
    let Ok(Some(san)) = cert.subject_alternative_name() else {
        return false;
    };
    for name in &san.value.general_names {
        if let GeneralName::IPAddress(bytes) = name {
            let parsed = match bytes.len() {
                4 => Some(IpAddr::V4(Ipv4Addr::new(
                    bytes[0], bytes[1], bytes[2], bytes[3],
                ))),
                16 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(bytes);
                    Some(IpAddr::from(octets))
                }
                _ => None,
            };
            if parsed == Some(expected_ip) {
                return true;
            }
        }
    }
    false
}

fn build_raw_server_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<rustls::ServerConfig, HostError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| HostError::Tls(format!("failed to decode cert chain PEM: {err}")))?;
    if certs.is_empty() {
        return Err(HostError::Tls("certificate PEM contains no certificates".to_owned()));
    }

    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|err| HostError::Tls(format!("failed to decode private key PEM: {err}")))?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| HostError::Tls(format!("failed to configure TLS versions: {err}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| HostError::Tls(format!("certificate and key do not match: {err}")))?;

    // Advertise HTTP/1.1 explicitly so WebSocket upgrades remain universally compatible.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

fn is_safe_hostname(fqdn: &str) -> bool {
    !fqdn.is_empty()
        && fqdn.len() <= 253
        && !fqdn.starts_with('-')
        && fqdn
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}
