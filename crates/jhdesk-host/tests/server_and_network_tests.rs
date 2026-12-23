use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use jhdesk_core::auth::AuthManager;
use jhdesk_host::config::HostConfig;
use jhdesk_host::network::{
    build_rustls_server_config, cert_sha256_fingerprint, load_or_provision_tls,
    parse_tailscale_status, TailscaleIdentity,
};
use jhdesk_host::server::{
    build_router, content_type_for_path, ServerState, SignalFuture, SignalHandler,
};
use jhdesk_host::HostError;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;
use x509_parser::extensions::GeneralName;
use x509_parser::oid_registry::OID_KEY_TYPE_EC_PUBLIC_KEY;
use x509_parser::pem::parse_x509_pem;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("jhdesk-host-test-{prefix}-{pid}-{id}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct MockSignalHandler {
    offers: Mutex<Vec<(String, String)>>,
    ice_candidates: Mutex<Vec<(String, String)>>,
    last_host_ice_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    offer_error: Mutex<Option<HostError>>,
    ice_error: Mutex<Option<HostError>>,
}

impl SignalHandler for MockSignalHandler {
    fn handle_offer(
        &self,
        device_id: String,
        sdp_offer: String,
        host_ice_tx: mpsc::UnboundedSender<String>,
    ) -> SignalFuture<'_, Result<String, HostError>> {
        Box::pin(async move {
            *self.last_host_ice_tx.lock().await = Some(host_ice_tx.clone());
            if let Some(err) = self.offer_error.lock().await.clone() {
                return Err(err);
            }
            self.offers.lock().await.push((device_id, sdp_offer));
            let _ = host_ice_tx.send("candidate:host-1".to_owned());
            Ok("v=0 mock-answer".to_owned())
        })
    }

    fn add_ice_candidate(
        &self,
        device_id: String,
        candidate: String,
    ) -> SignalFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            if let Some(err) = self.ice_error.lock().await.clone() {
                return Err(err);
            }
            self.ice_candidates
                .lock()
                .await
                .push((device_id, candidate));
            Ok(())
        })
    }
}

fn now_unix() -> Result<u64, Box<dyn std::error::Error>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn make_state(
    dir: &Path,
    signal: Arc<MockSignalHandler>,
) -> Result<Arc<ServerState>, Box<dyn std::error::Error>> {
    let auth = AuthManager::new(dir.join("devices.json"))?;
    Ok(Arc::new(ServerState {
        auth: Arc::new(RwLock::new(auth)),
        signal,
        host_name: "test-mac".to_owned(),
        is_tailscale_trusted: false,
    }))
}

async fn read_json(body: Body) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let bytes = to_bytes(body, 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn generate_test_cert_window(
    fqdn: &str,
    not_before_offset: Duration,
    not_after_offset: Duration,
) -> Result<(Vec<u8>, Vec<u8>), Box<dyn std::error::Error>> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::new(Vec::new())?;
    params.subject_alt_names = vec![SanType::DnsName(fqdn.try_into()?)];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, fqdn);
    params.distinguished_name = dn;
    let now = OffsetDateTime::now_utc();
    params.not_before = now + not_before_offset;
    params.not_after = now + not_after_offset;
    let cert = params.self_signed(&key_pair)?;
    Ok((
        cert.pem().into_bytes(),
        key_pair.serialize_pem().into_bytes(),
    ))
}

fn generate_test_cert(
    fqdn: &str,
    valid_days: i64,
) -> Result<(Vec<u8>, Vec<u8>), Box<dyn std::error::Error>> {
    generate_test_cert_window(fqdn, -Duration::hours(1), Duration::days(valid_days))
}

#[test]
fn parse_tailscale_status_extracts_fqdn_without_trailing_dot_and_ipv4(
) -> Result<(), Box<dyn std::error::Error>> {
    let json = r#"{
        "BackendState": "Running",
        "Self": {
            "DNSName": "mac-studio.tail1234.ts.net.",
            "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.101.102.103"]
        }
    }"#;
    let identity = parse_tailscale_status(json)?;
    assert_eq!(identity.fqdn.as_deref(), Some("mac-studio.tail1234.ts.net"));
    assert_eq!(identity.ipv4.as_deref(), Some("100.101.102.103"));

    let empty = parse_tailscale_status(r#"{ "Self": { "DNSName": "", "TailscaleIPs": [] } }"#)?;
    assert_eq!(empty.fqdn, None);
    assert_eq!(empty.ipv4, None);

    let missing_self = parse_tailscale_status(r#"{ "BackendState": "Stopped" }"#)?;
    assert_eq!(missing_self.fqdn, None);
    assert_eq!(missing_self.ipv4, None);

    assert!(parse_tailscale_status("{not json").is_err());
    Ok(())
}

#[test]
fn fallback_self_signed_tls_generates_valid_ecdsa_cert_and_stable_fingerprint(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("self-signed-tls")?;
    let identity = TailscaleIdentity {
        fqdn: None,
        ipv4: Some("100.64.10.20".to_owned()),
    };

    let first = load_or_provision_tls(&identity, dir.path())?;
    assert!(!first.is_tailscale_trusted);
    assert_eq!(first.sha256_fingerprint.len(), 64);
    assert!(first
        .sha256_fingerprint
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    let (_, parsed_pem) = parse_x509_pem(&first.cert_pem)?;
    let expected_fp = hex::encode(Sha256::digest(&parsed_pem.contents));
    assert_eq!(first.sha256_fingerprint, expected_fp);
    assert_eq!(cert_sha256_fingerprint(&first.cert_pem)?, expected_fp);

    let cert = parsed_pem.parse_x509()?;
    assert_eq!(
        cert.public_key().algorithm.algorithm,
        OID_KEY_TYPE_EC_PUBLIC_KEY
    );

    let san_ext = cert
        .subject_alternative_name()?
        .ok_or("missing SAN extension")?;
    let mut dns_names = Vec::new();
    let mut ip_addrs = Vec::new();
    for name in &san_ext.value.general_names {
        match name {
            GeneralName::DNSName(dns) => dns_names.push((*dns).to_owned()),
            GeneralName::IPAddress(bytes) if bytes.len() == 4 => {
                let addr = std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
                ip_addrs.push(addr.to_string());
            }
            _ => {}
        }
    }
    assert!(dns_names.iter().any(|d| d == "localhost"));
    assert!(ip_addrs.iter().any(|ip| ip == "127.0.0.1"));
    assert!(ip_addrs.iter().any(|ip| ip == "100.64.10.20"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join("self-signed.key"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let _rustls_config = build_rustls_server_config(&first)?;

    let second = load_or_provision_tls(&identity, dir.path())?;
    assert!(!second.is_tailscale_trusted);
    assert_eq!(second.sha256_fingerprint, first.sha256_fingerprint);
    assert_eq!(second.cert_pem, first.cert_pem);
    Ok(())
}

#[test]
fn load_or_provision_tls_reuses_valid_retains_unexpired_on_renewal_failure_and_falls_back_when_expired(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir_valid = TestDir::new("ts-cert-valid")?;
    let fqdn = "mac-mini.tail999.ts.net";
    let (cert_pem, key_pem) = generate_test_cert(fqdn, 30)?;
    fs::write(dir_valid.path().join("tailscale.crt"), &cert_pem)?;
    fs::write(dir_valid.path().join("tailscale.key"), &key_pem)?;

    let identity = TailscaleIdentity {
        fqdn: Some(fqdn.to_owned()),
        ipv4: Some("100.64.0.9".to_owned()),
    };
    let loaded = load_or_provision_tls(&identity, dir_valid.path())?;
    assert!(loaded.is_tailscale_trusted);
    assert_eq!(loaded.sha256_fingerprint, cert_sha256_fingerprint(&cert_pem)?);

    // (a) Unexpired cert with < 14 days remaining: renewal fails, retain cached Tailscale cert.
    let dir_expiring = TestDir::new("ts-cert-expiring")?;
    let (exp_cert, exp_key) = generate_test_cert(fqdn, 5)?;
    fs::write(dir_expiring.path().join("tailscale.crt"), &exp_cert)?;
    fs::write(dir_expiring.path().join("tailscale.key"), &exp_key)?;
    let retained = load_or_provision_tls(&identity, dir_expiring.path())?;
    assert!(retained.is_tailscale_trusted);
    assert_eq!(
        retained.sha256_fingerprint,
        cert_sha256_fingerprint(&exp_cert)?
    );

    // (b) Actually expired cert: renewal fails, fall back to self-signed cert.
    let dir_expired = TestDir::new("ts-cert-expired")?;
    let (dead_cert, dead_key) =
        generate_test_cert_window(fqdn, -Duration::days(30), -Duration::days(1))?;
    fs::write(dir_expired.path().join("tailscale.crt"), &dead_cert)?;
    fs::write(dir_expired.path().join("tailscale.key"), &dead_key)?;
    let fallback = load_or_provision_tls(&identity, dir_expired.path())?;
    assert!(!fallback.is_tailscale_trusted);
    assert_ne!(
        fallback.sha256_fingerprint,
        cert_sha256_fingerprint(&dead_cert)?
    );
    Ok(())
}

#[tokio::test]
async fn pairing_endpoint_issues_token_and_revoked_token_rejected_on_signal_ws(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("pair-and-ws")?;
    let signal = Arc::new(MockSignalHandler::default());
    let state = make_state(dir.path(), Arc::clone(&signal))?;
    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);

    let router = build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Wrong pairing code -> 401
    let bad_resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/pair")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "code": "000000",
                        "device_name": "Phone",
                        "platform": "iOS"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);

    // Valid pairing code -> 200 + token
    let ok_resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/pair")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "code": challenge.code,
                        "device_name": "  My iPhone  ",
                        "platform": "  iOS 18  "
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let pair_json = read_json(ok_resp.into_body()).await?;
    let device_id = pair_json["device_id"]
        .as_str()
        .ok_or("missing device_id")?
        .to_owned();
    let token = pair_json["token"]
        .as_str()
        .ok_or("missing token")?
        .to_owned();
    assert_eq!(pair_json["host_name"].as_str(), Some("test-mac"));

    // GET /api/v1/devices without token -> 401
    let unauth_devices = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/devices")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(unauth_devices.status(), StatusCode::UNAUTHORIZED);

    // GET /api/v1/devices with valid bearer token -> 200 and no token_hash_hex leak
    let devices_resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/devices")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(devices_resp.status(), StatusCode::OK);
    let devices_json = read_json(devices_resp.into_body()).await?;
    let devices_arr = devices_json
        .as_array()
        .ok_or("devices response must be an array")?;
    assert_eq!(devices_arr.len(), 1);
    assert_eq!(devices_arr[0]["device_id"].as_str(), Some(device_id.as_str()));
    assert_eq!(devices_arr[0]["name"].as_str(), Some("My iPhone"));
    assert_eq!(devices_arr[0]["platform"].as_str(), Some("iOS 18"));
    assert!(devices_arr[0].get("token_hash_hex").is_none());

    // WS without token -> 401
    let ws_no_auth = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws")).await;
    match ws_no_auth {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => return Err(format!("expected HTTP 401 for unauth ws, got {other:?}").into()),
    }

    // WS with invalid query token -> 401
    let ws_bad_query =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws?token=bad")).await;
    match ws_bad_query {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => return Err(format!("expected HTTP 401 for bad ws query, got {other:?}").into()),
    }

    // WS with valid query token -> 101 + offer/answer/trickle ICE
    let (mut ws_stream, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws?token={token}"))
            .await?;
    ws_stream
        .send(WsMessage::Text(
            serde_json::json!({"type": "offer", "sdp": "v=0 mock-offer"})
                .to_string()
                .into(),
        ))
        .await?;

    let first_msg = ws_stream
        .next()
        .await
        .ok_or("missing answer frame")??
        .into_text()?;
    let first_json: serde_json::Value = serde_json::from_str(&first_msg)?;
    assert_eq!(first_json["type"].as_str(), Some("answer"));
    assert_eq!(first_json["sdp"].as_str(), Some("v=0 mock-answer"));

    let second_msg = ws_stream
        .next()
        .await
        .ok_or("missing host ice frame")??
        .into_text()?;
    let second_json: serde_json::Value = serde_json::from_str(&second_msg)?;
    assert_eq!(second_json["type"].as_str(), Some("ice"));
    assert_eq!(second_json["candidate"].as_str(), Some("candidate:host-1"));

    ws_stream
        .send(WsMessage::Text(
            serde_json::json!({"type": "ice", "candidate": "candidate:client-1"})
                .to_string()
                .into(),
        ))
        .await?;
    // Invalid frame yields JSON error message without closing socket
    ws_stream
        .send(WsMessage::Text("{not valid json".into()))
        .await?;
    let err_msg = ws_stream
        .next()
        .await
        .ok_or("missing error frame")??
        .into_text()?;
    let err_json: serde_json::Value = serde_json::from_str(&err_msg)?;
    assert_eq!(err_json["type"].as_str(), Some("error"));

    let _ = ws_stream.close(None).await;

    assert_eq!(
        signal.offers.lock().await.as_slice(),
        &[(device_id.clone(), "v=0 mock-offer".to_owned())]
    );
    assert_eq!(
        signal.ice_candidates.lock().await.as_slice(),
        &[(device_id.clone(), "candidate:client-1".to_owned())]
    );

    // WS with Authorization: Bearer header -> 101
    let mut req = format!("ws://{addr}/api/v1/signal/ws").into_client_request()?;
    req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse()?,
    );
    let (mut ws_hdr, _) = tokio_tungstenite::connect_async(req).await?;
    let _ = ws_hdr.close(None).await;

    // Revoke device -> HTTP devices and WS (query + header) immediately return 401
    let revoked = state.auth.write().await.revoke_device(&device_id)?;
    assert!(revoked);

    let revoked_devices = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/devices")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(revoked_devices.status(), StatusCode::UNAUTHORIZED);

    let ws_revoked_query =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws?token={token}"))
            .await;
    match ws_revoked_query {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => return Err(format!("expected HTTP 401 for revoked query ws, got {other:?}").into()),
    }

    let mut revoked_req = format!("ws://{addr}/api/v1/signal/ws").into_client_request()?;
    revoked_req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse()?,
    );
    let ws_revoked_hdr = tokio_tungstenite::connect_async(revoked_req).await;
    match ws_revoked_hdr {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => return Err(format!("expected HTTP 401 for revoked hdr ws, got {other:?}").into()),
    }

    server_task.abort();
    Ok(())
}

#[tokio::test]
async fn pair_endpoint_rejects_invalid_device_name_and_platform(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("pair-validation")?;
    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;
    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);

    let overlong = "a".repeat(129);
    let bad_cases = vec![
        ("", "iOS"),
        ("   \t ", "iOS"),
        (overlong.as_str(), "iOS"),
        ("bad\nname", "iOS"),
        ("bad\x07name", "iOS"),
        ("Phone", ""),
        ("Phone", "   "),
        ("Phone", overlong.as_str()),
        ("Phone", "iOS\r\n"),
    ];

    for (name, platform) in bad_cases {
        let resp = build_router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/pair")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "code": challenge.code,
                            "device_name": name,
                            "platform": platform
                        })
                        .to_string(),
                    ))?,
            )
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for name={name:?}, platform={platform:?}"
        );
    }

    // Invalid metadata requests must not have consumed or locked out the challenge.
    let valid_resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/pair")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "code": challenge.code,
                        "device_name": "종호의 iPhone",
                        "platform": "iOS"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(valid_resp.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn pair_endpoint_enforces_bruteforce_lockout() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("pair-lockout")?;
    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;
    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);

    for _ in 0..5 {
        let wrong_code = if challenge.code == "000000" {
            "111111"
        } else {
            "000000"
        };
        let resp = build_router(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/pair")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "code": wrong_code,
                            "device_name": "Attacker",
                            "platform": "Web"
                        })
                        .to_string(),
                    ))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    let locked_resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/pair")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "code": challenge.code,
                        "device_name": "Legit",
                        "platform": "iOS"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(locked_resp.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn ws_auth_does_not_fall_back_to_query_when_bearer_header_is_invalid(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("ws-header-precedence")?;
    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;
    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);
    let (_, token) = state
        .auth
        .write()
        .await
        .complete_pairing(&challenge.code, "Phone", "iOS", now_unix()?)?;

    let resp = build_router(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/signal/ws?token={token}"))
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn static_asset_content_types_health_and_spa_fallback(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("static-assets")?;
    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;

    let health = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/health")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(health.status(), StatusCode::OK);
    let health_json = read_json(health.into_body()).await?;
    assert_eq!(health_json["status"].as_str(), Some("ok"));
    assert_eq!(health_json["host_name"].as_str(), Some("test-mac"));
    assert_eq!(health_json["tls_trusted"].as_bool(), Some(false));

    let root = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/").body(Body::empty())?)
        .await?;
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(
        root.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    let root_html = String::from_utf8(to_bytes(root.into_body(), 64 * 1024).await?.to_vec())?;
    assert!(root_html.contains("jhdesk"));
    assert!(root_html.contains("/manifest.json"));

    let manifest = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/manifest.json").body(Body::empty())?)
        .await?;
    assert_eq!(manifest.status(), StatusCode::OK);
    assert_eq!(
        manifest
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/manifest+json; charset=utf-8")
    );
    let manifest_json = read_json(manifest.into_body()).await?;
    assert_eq!(manifest_json["display"].as_str(), Some("standalone"));
    assert_eq!(manifest_json["start_url"].as_str(), Some("/"));
    assert!(root_html.contains("/apple-touch-icon.png"));

    for png_path in ["/apple-touch-icon.png", "/icon-192.png", "/icon-512.png"] {
        let png_resp = build_router(Arc::clone(&state))
            .oneshot(Request::builder().uri(png_path).body(Body::empty())?)
            .await?;
        assert_eq!(png_resp.status(), StatusCode::OK);
        assert_eq!(
            png_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        let png_bytes = to_bytes(png_resp.into_body(), 1024 * 1024).await?;
        assert!(
            png_bytes.starts_with(&[0x89, b'P', b'N', b'G']),
            "invalid PNG magic for {png_path}"
        );
    }

    let sw = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/sw.js").body(Body::empty())?)
        .await?;
    assert_eq!(sw.status(), StatusCode::OK);
    assert_eq!(
        sw.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/javascript; charset=utf-8")
    );

    let icon = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/icon.svg").body(Body::empty())?)
        .await?;
    assert_eq!(icon.status(), StatusCode::OK);
    assert_eq!(
        icon.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/svg+xml")
    );

    // Confirm the hashed Vite JS bundle referenced by index.html is actually embedded.
    let js_path = root_html
        .split('"')
        .find(|part| part.starts_with("/assets/") && part.ends_with(".js"))
        .ok_or("missing bundled /assets/*.js script tag in index.html")?;
    let js_asset = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri(js_path).body(Body::empty())?)
        .await?;
    assert_eq!(js_asset.status(), StatusCode::OK);
    assert_eq!(
        js_asset
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/javascript; charset=utf-8")
    );

    let css_path = root_html
        .split('"')
        .find(|part| part.starts_with("/assets/") && part.ends_with(".css"))
        .ok_or("missing bundled /assets/*.css link tag in index.html")?;
    let css_asset = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri(css_path).body(Body::empty())?)
        .await?;
    assert_eq!(css_asset.status(), StatusCode::OK);
    assert_eq!(
        css_asset
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/css; charset=utf-8")
    );

    let spa = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .uri("/connect/home")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(spa.status(), StatusCode::OK);
    assert_eq!(
        spa.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );

    let missing_js = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/missing.js").body(Body::empty())?)
        .await?;
    assert_eq!(missing_js.status(), StatusCode::NOT_FOUND);

    let missing_api = build_router(state)
        .oneshot(
            Request::builder()
                .uri("/api/v1/does-not-exist")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing_api.status(), StatusCode::NOT_FOUND);

    assert_eq!(
        content_type_for_path("manifest.json"),
        "application/manifest+json; charset=utf-8"
    );
    assert_eq!(
        content_type_for_path("app.js"),
        "application/javascript; charset=utf-8"
    );
    assert_eq!(content_type_for_path("styles.css"), "text/css; charset=utf-8");
    assert_eq!(content_type_for_path("icon.svg"), "image/svg+xml");
    assert_eq!(content_type_for_path("icon.png"), "image/png");
    assert_eq!(content_type_for_path("module.wasm"), "application/wasm");
    Ok(())
}

#[test]
fn host_config_persists_and_reloads() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("config")?;
    let loaded_default = HostConfig::load_or_default(dir.path())?;
    assert_eq!(loaded_default.data_dir, dir.path());
    assert!(loaded_default.prevent_idle_sleep_on_ac);

    let custom = HostConfig {
        listen_port: 9443,
        receive_dir: dir.path().join("incoming"),
        prevent_idle_sleep_on_ac: false,
        data_dir: dir.path().to_path_buf(),
    };
    custom.save()?;

    let reloaded = HostConfig::load_or_default(dir.path())?;
    assert_eq!(reloaded, custom);
    assert_eq!(reloaded.auth_store_path(), dir.path().join("devices.json"));
    assert_eq!(reloaded.cert_dir(), dir.path().join("certs"));
    Ok(())
}

#[tokio::test]
async fn signal_ws_revokes_open_session_rejects_binary_and_forwards_handler_errors(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("ws-edge-cases")?;
    let signal = Arc::new(MockSignalHandler::default());
    let state = make_state(dir.path(), Arc::clone(&signal))?;
    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);
    let (device, token) = state
        .auth
        .write()
        .await
        .complete_pairing(&challenge.code, "Phone", "iOS", now_unix()?)?;

    let router = build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // 1. Binary frame returns structured JSON error without closing the socket.
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws?token={token}"))
            .await?;
    ws.send(WsMessage::Binary(vec![0x01, 0x02, 0x03].into()))
        .await?;
    let bin_err_text = ws
        .next()
        .await
        .ok_or("missing binary error frame")??
        .into_text()?;
    let bin_err_json: serde_json::Value = serde_json::from_str(&bin_err_text)?;
    assert_eq!(bin_err_json["type"].as_str(), Some("error"));
    assert_eq!(
        bin_err_json["message"].as_str(),
        Some("binary signaling messages are not supported")
    );

    // 2. SignalHandler errors from handle_offer and add_ice_candidate are forwarded as JSON errors.
    *signal.offer_error.lock().await = Some(HostError::Signaling("offer rejected".to_owned()));
    ws.send(WsMessage::Text(
        serde_json::json!({"type": "offer", "sdp": "v=0 bad"})
            .to_string()
            .into(),
    ))
    .await?;
    let offer_err_text = ws
        .next()
        .await
        .ok_or("missing offer error frame")??
        .into_text()?;
    let offer_err_json: serde_json::Value = serde_json::from_str(&offer_err_text)?;
    assert_eq!(offer_err_json["type"].as_str(), Some("error"));
    assert_eq!(
        offer_err_json["message"].as_str(),
        Some("signaling error: offer rejected")
    );
    *signal.offer_error.lock().await = None;

    *signal.ice_error.lock().await = Some(HostError::Signaling("bad ice".to_owned()));
    ws.send(WsMessage::Text(
        serde_json::json!({"type": "ice", "candidate": "candidate:bad"})
            .to_string()
            .into(),
    ))
    .await?;
    let ice_err_text = ws
        .next()
        .await
        .ok_or("missing ice error frame")??
        .into_text()?;
    let ice_err_json: serde_json::Value = serde_json::from_str(&ice_err_text)?;
    assert_eq!(ice_err_json["type"].as_str(), Some("error"));
    assert_eq!(
        ice_err_json["message"].as_str(),
        Some("signaling error: bad ice")
    );
    *signal.ice_error.lock().await = None;

    // 3. Socket is still healthy after errors; valid offer succeeds.
    ws.send(WsMessage::Text(
        serde_json::json!({"type": "offer", "sdp": "v=0 ok"})
            .to_string()
            .into(),
    ))
    .await?;
    let answer_text = ws.next().await.ok_or("missing answer frame")??.into_text()?;
    let answer_json: serde_json::Value = serde_json::from_str(&answer_text)?;
    assert_eq!(answer_json["type"].as_str(), Some("answer"));
    let host_ice_text = ws.next().await.ok_or("missing host ice")??.into_text()?;
    let host_ice_json: serde_json::Value = serde_json::from_str(&host_ice_text)?;
    assert_eq!(host_ice_json["type"].as_str(), Some("ice"));

    // 4. Mid-session revocation on incoming text frame sends error + close and skips handler.
    assert!(state.auth.write().await.revoke_device(&device.device_id)?);
    ws.send(WsMessage::Text(
        serde_json::json!({"type": "ice", "candidate": "candidate:after-revoke"})
            .to_string()
            .into(),
    ))
    .await?;
    let revoked_err_text = ws
        .next()
        .await
        .ok_or("missing revoked error frame")??
        .into_text()?;
    let revoked_err_json: serde_json::Value = serde_json::from_str(&revoked_err_text)?;
    assert_eq!(revoked_err_json["type"].as_str(), Some("error"));
    assert_eq!(revoked_err_json["message"].as_str(), Some("device revoked"));
    match ws.next().await {
        Some(Ok(WsMessage::Close(_))) | None => {}
        other => return Err(format!("expected Close after revocation, got {other:?}").into()),
    }
    assert!(signal.ice_candidates.lock().await.is_empty());

    // 5. Mid-session revocation on outgoing host ICE candidate also sends error + close.
    let challenge2 = state.auth.write().await.create_pairing_challenge(now_unix()?);
    let (device2, token2) = state
        .auth
        .write()
        .await
        .complete_pairing(&challenge2.code, "Phone2", "iOS", now_unix()?)?;
    let (mut ws2, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/signal/ws?token={token2}"))
            .await?;
    ws2.send(WsMessage::Text(
        serde_json::json!({"type": "offer", "sdp": "v=0 ok-2"})
            .to_string()
            .into(),
    ))
    .await?;
    let _ = ws2.next().await.ok_or("missing answer 2")??;
    let _ = ws2.next().await.ok_or("missing ice 2")??;
    let host_ice_tx = signal
        .last_host_ice_tx
        .lock()
        .await
        .clone()
        .ok_or("missing captured host_ice_tx")?;

    assert!(state.auth.write().await.revoke_device(&device2.device_id)?);
    host_ice_tx.send("candidate:late-after-revoke".to_owned())?;
    let late_err_text = ws2
        .next()
        .await
        .ok_or("missing late revoked error frame")??
        .into_text()?;
    let late_err_json: serde_json::Value = serde_json::from_str(&late_err_text)?;
    assert_eq!(late_err_json["type"].as_str(), Some("error"));
    assert_eq!(late_err_json["message"].as_str(), Some("device revoked"));
    match ws2.next().await {
        Some(Ok(WsMessage::Close(_))) | None => {}
        other => return Err(format!("expected Close after host-ice revocation, got {other:?}").into()),
    }

    server_task.abort();
    Ok(())
}

#[tokio::test]
async fn https_server_serves_health_over_rustls() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("https-e2e")?;
    let identity = TailscaleIdentity {
        fqdn: None,
        ipv4: None,
    };
    let tls = load_or_provision_tls(&identity, dir.path())?;
    let rustls_config = build_rustls_server_config(&tls)?;

    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;
    let router = build_router(state);

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = std_listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum_server::from_tcp_rustls(std_listener, rustls_config)
            .serve(router.into_make_service())
            .await;
    });

    let mut roots = rustls::RootCertStore::empty();
    let cert_der = CertificateDer::from_pem_slice(&tls.cert_pem)?;
    roots.add(cert_der)?;
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_cfg));

    let tcp = TcpStream::connect(addr).await?;
    let server_name = ServerName::try_from("localhost")?;
    let mut tls_stream = connector.connect(server_name, tcp).await?;
    tls_stream
        .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut raw_response = Vec::new();
    tls_stream.read_to_end(&mut raw_response).await?;
    let text = String::from_utf8(raw_response)?;
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(text.contains("\"status\":\"ok\""));

    server_task.abort();
    Ok(())
}

#[tokio::test]
async fn bind_tcp_listener_reports_occupied_port_error_and_serves_with_listener(
) -> Result<(), Box<dyn std::error::Error>> {
    use jhdesk_host::server::{bind_tcp_listener, run_https_server_with_listener};

    let dir = TestDir::new("bind-listener")?;
    let identity = TailscaleIdentity {
        fqdn: None,
        ipv4: None,
    };
    let tls = load_or_provision_tls(&identity, dir.path())?;
    let state = make_state(dir.path(), Arc::new(MockSignalHandler::default()))?;

    let listener = bind_tcp_listener("127.0.0.1:0".parse()?)?;
    let addr = listener.local_addr()?;

    let dup_err = bind_tcp_listener(addr).err();
    assert!(
        matches!(dup_err, Some(HostError::Server(_))),
        "expected bind failure on occupied port, got {dup_err:?}"
    );

    let tls_for_server = tls.clone();
    let server_task = tokio::spawn(async move {
        let _ = run_https_server_with_listener(listener, &tls_for_server, state).await;
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(&tls.cert_pem)?)?;
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_cfg));

    let tcp = TcpStream::connect(addr).await?;
    let mut tls_stream = connector
        .connect(ServerName::try_from("localhost")?, tcp)
        .await?;
    tls_stream
        .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut raw_response = Vec::new();
    tls_stream.read_to_end(&mut raw_response).await?;
    let text = String::from_utf8(raw_response)?;
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(text.contains("\"status\":\"ok\""));

    server_task.abort();
    Ok(())
}
