#![forbid(unsafe_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use jhdesk_core::auth::AuthManager;
use jhdesk_core::CoreError;
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, RwLock};

use crate::network::{build_rustls_server_config, TlsMaterial};
use crate::HostError;

const MAX_METADATA_CHARS: usize = 128;

pub type SignalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait SignalHandler: Send + Sync {
    fn handle_offer(
        &self,
        device_id: String,
        sdp_offer: String,
        host_ice_tx: mpsc::UnboundedSender<String>,
    ) -> SignalFuture<'_, Result<String, HostError>>;

    fn add_ice_candidate(
        &self,
        device_id: String,
        candidate: String,
    ) -> SignalFuture<'_, Result<(), HostError>>;
}

pub struct ServerState {
    pub auth: Arc<RwLock<AuthManager>>,
    pub signal: Arc<dyn SignalHandler>,
    pub host_name: String,
    pub is_tailscale_trusted: bool,
}

#[derive(RustEmbed)]
#[folder = "assets/"]
struct PwaAssets;

#[derive(Clone)]
struct AuthenticatedDevice {
    device_id: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
}

#[derive(Serialize)]
struct HealthResponse<'a> {
    status: &'static str,
    host_name: &'a str,
    tls_trusted: bool,
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
    device_name: String,
    platform: String,
}

#[derive(Serialize)]
struct PairResponse<'a> {
    device_id: String,
    token: String,
    host_name: &'a str,
}

#[derive(Serialize)]
struct DeviceSummary {
    device_id: String,
    name: String,
    platform: String,
    paired_at_unix: u64,
}

#[derive(Deserialize)]
struct WsAuthQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientSignalMessage {
    Offer { sdp: String },
    Ice { candidate: String },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerSignalMessage {
    Answer { sdp: String },
    Ice { candidate: String },
    Error { message: String },
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    let ws_route = get(signal_ws_handler).route_layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        require_ws_auth,
    ));

    Router::new()
        .route("/api/v1/health", get(health_handler))
        .route("/api/v1/pair", post(pair_handler))
        .route("/api/v1/devices", get(devices_handler))
        .route("/api/v1/signal/ws", ws_route)
        .route("/", get(index_handler))
        .fallback(static_asset_handler)
        .with_state(state)
}

pub fn bind_tcp_listener(addr: SocketAddr) -> Result<std::net::TcpListener, HostError> {
    std::net::TcpListener::bind(addr)
        .map_err(|err| HostError::Server(format!("failed to bind {addr}: {err}")))
}

pub async fn run_https_server_with_listener(
    listener: std::net::TcpListener,
    tls: &TlsMaterial,
    state: Arc<ServerState>,
) -> Result<(), HostError> {
    let rustls_config = build_rustls_server_config(tls)?;
    let router = build_router(state);
    axum_server::from_tcp_rustls(listener, rustls_config)
        .serve(router.into_make_service())
        .await
        .map_err(|err| HostError::Server(err.to_string()))
}

pub async fn run_https_server(
    addr: SocketAddr,
    tls: &TlsMaterial,
    state: Arc<ServerState>,
) -> Result<(), HostError> {
    let listener = bind_tcp_listener(addr)?;
    run_https_server_with_listener(listener, tls, state).await
}

pub fn content_type_for_path(path: &str) -> &'static str {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if file_name.eq_ignore_ascii_case("manifest.json") {
        return "application/manifest+json; charset=utf-8";
    }

    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn health_handler(State(state): State<Arc<ServerState>>) -> Response {
    Json(HealthResponse {
        status: "ok",
        host_name: &state.host_name,
        tls_trusted: state.is_tailscale_trusted,
    })
    .into_response()
}

async fn pair_handler(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<PairRequest>,
) -> Response {
    let Some(device_name) = validate_and_trim_metadata(&req.device_name) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid device_name or platform");
    };
    let Some(platform) = validate_and_trim_metadata(&req.platform) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid device_name or platform");
    };

    let Ok(now_unix) = current_unix_secs() else {
        tracing::error!("system clock is before UNIX_EPOCH during pairing");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };

    let result = {
        let mut auth = state.auth.write().await;
        auth.complete_pairing(&req.code, device_name, platform, now_unix)
    };

    match result {
        Ok((device, token)) => Json(PairResponse {
            device_id: device.device_id,
            token,
            host_name: &state.host_name,
        })
        .into_response(),
        Err(CoreError::AuthFailed) => {
            error_response(StatusCode::UNAUTHORIZED, "authentication failed")
        }
        Err(err) => {
            tracing::error!(error = %err, "pairing store error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

async fn devices_handler(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    let Ok(Some(token)) = extract_bearer_token(&headers) else {
        return error_response(StatusCode::UNAUTHORIZED, "authentication failed");
    };

    let auth = state.auth.read().await;
    if auth.verify_token(token).is_none() {
        return error_response(StatusCode::UNAUTHORIZED, "authentication failed");
    }

    let devices: Vec<DeviceSummary> = auth
        .list_devices()
        .iter()
        .map(|device| DeviceSummary {
            device_id: device.device_id.clone(),
            name: device.name.clone(),
            platform: device.platform.clone(),
            paired_at_unix: device.paired_at_unix,
        })
        .collect();
    Json(devices).into_response()
}

async fn require_ws_auth(
    State(state): State<Arc<ServerState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let query_token = Query::<WsAuthQuery>::try_from_uri(req.uri())
        .ok()
        .and_then(|q| q.0.token);

    let candidate_token = match extract_bearer_token(req.headers()) {
        Ok(Some(token)) => token,
        // Never fall back to ?token= if an Authorization header was present but invalid.
        Err(()) => return error_response(StatusCode::UNAUTHORIZED, "authentication failed"),
        Ok(None) => match query_token.as_deref() {
            Some(token) if !token.is_empty() => token,
            _ => return error_response(StatusCode::UNAUTHORIZED, "authentication failed"),
        },
    };

    let device_id = {
        let auth = state.auth.read().await;
        auth.verify_token(candidate_token)
            .map(|device| device.device_id.clone())
    };

    let Some(device_id) = device_id else {
        return error_response(StatusCode::UNAUTHORIZED, "authentication failed");
    };

    req.extensions_mut()
        .insert(AuthenticatedDevice { device_id });
    next.run(req).await
}

async fn signal_ws_handler(
    State(state): State<Arc<ServerState>>,
    Extension(device): Extension<AuthenticatedDevice>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_signal_socket(socket, state, device.device_id))
}

async fn handle_signal_socket(mut socket: WebSocket, state: Arc<ServerState>, device_id: String) {
    let (host_ice_tx, mut host_ice_rx) = mpsc::unbounded_channel::<String>();

    loop {
        tokio::select! {
            Some(candidate) = host_ice_rx.recv() => {
                if !is_device_paired(&state, &device_id).await {
                    let _ = send_revoked_and_close(&mut socket).await;
                    break;
                }
                if send_signal_json(&mut socket, &ServerSignalMessage::Ice { candidate }).await.is_err() {
                    break;
                }
            }
            maybe_msg = socket.recv() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        if !is_device_paired(&state, &device_id).await {
                            let _ = send_revoked_and_close(&mut socket).await;
                            break;
                        }

                        let reply = match serde_json::from_str::<ClientSignalMessage>(&text) {
                            Ok(ClientSignalMessage::Offer { sdp }) => {
                                match state
                                    .signal
                                    .handle_offer(device_id.clone(), sdp, host_ice_tx.clone())
                                    .await
                                {
                                    Ok(answer_sdp) => Some(ServerSignalMessage::Answer { sdp: answer_sdp }),
                                    Err(err) => Some(ServerSignalMessage::Error { message: err.to_string() }),
                                }
                            }
                            Ok(ClientSignalMessage::Ice { candidate }) => {
                                match state
                                    .signal
                                    .add_ice_candidate(device_id.clone(), candidate)
                                    .await
                                {
                                    Ok(()) => None,
                                    Err(err) => Some(ServerSignalMessage::Error { message: err.to_string() }),
                                }
                            }
                            Err(_) => Some(ServerSignalMessage::Error {
                                message: "invalid signaling message".to_owned(),
                            }),
                        };

                        if let Some(msg) = reply {
                            if send_signal_json(&mut socket, &msg).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        if send_signal_json(
                            &mut socket,
                            &ServerSignalMessage::Error {
                                message: "binary signaling messages are not supported".to_owned(),
                            },
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }
}

async fn send_signal_json(socket: &mut WebSocket, msg: &ServerSignalMessage) -> Result<(), HostError> {
    let encoded = serde_json::to_string(msg)
        .map_err(|err| HostError::Signaling(format!("failed to encode signal message: {err}")))?;
    socket
        .send(Message::Text(encoded.into()))
        .await
        .map_err(|err| HostError::Signaling(format!("failed to send signal message: {err}")))
}

async fn index_handler() -> Response {
    serve_index_html()
}

async fn static_asset_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return error_response(StatusCode::NOT_FOUND, "not found");
    }
    if path.contains('\0') || path.split('/').any(|segment| segment == "..") {
        return error_response(StatusCode::BAD_REQUEST, "invalid path");
    }
    if path.is_empty() {
        return serve_index_html();
    }

    if let Some(asset) = PwaAssets::get(path) {
        return asset_response(asset.data.into_owned(), content_type_for_path(path));
    }

    let last_segment = path.rsplit('/').next().unwrap_or(path);
    if last_segment.contains('.') {
        return error_response(StatusCode::NOT_FOUND, "not found");
    }

    serve_index_html()
}

fn serve_index_html() -> Response {
    match PwaAssets::get("index.html") {
        Some(asset) => asset_response(asset.data.into_owned(), "text/html; charset=utf-8"),
        None => error_response(StatusCode::NOT_FOUND, "index.html not bundled"),
    }
}

fn asset_response(bytes: Vec<u8>, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn error_response(status: StatusCode, message: &'static str) -> Response {
    (status, Json(ErrorResponse { error: message })).into_response()
}

fn extract_bearer_token(headers: &HeaderMap) -> Result<Option<&str>, ()> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let raw = first.to_str().map_err(|_| ())?;
    let (scheme, token) = raw.split_once(' ').ok_or(())?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(());
    }
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.contains(' ') {
        return Err(());
    }
    Ok(Some(trimmed))
}

async fn is_device_paired(state: &ServerState, device_id: &str) -> bool {
    let auth = state.auth.read().await;
    auth.list_devices().iter().any(|d| d.device_id == device_id)
}

async fn send_revoked_and_close(socket: &mut WebSocket) -> Result<(), HostError> {
    let _ = send_signal_json(
        socket,
        &ServerSignalMessage::Error {
            message: "device revoked".to_owned(),
        },
    )
    .await;
    let _ = socket.send(Message::Close(None)).await;
    Ok(())
}

fn validate_and_trim_metadata(raw: &str) -> Option<&str> {
    if raw.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_METADATA_CHARS {
        return None;
    }
    Some(trimmed)
}

fn current_unix_secs() -> Result<u64, HostError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|err| HostError::Server(format!("system clock error: {err}")))
}
