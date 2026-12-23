#![forbid(unsafe_code)]

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tokio_tungstenite::WebSocketStream;

use crate::tls::{
    build_rustls_client_config, format_authority, map_io_or_rustls_error, normalize_address,
    server_name_for_address,
};
use crate::ClientError;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHealthInfo {
    pub status: String,
    pub host_name: String,
    pub tls_trusted: bool,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct PairResult {
    pub device_id: String,
    pub token: String,
    pub host_name: String,
}

impl fmt::Debug for PairResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairResult")
            .field("device_id", &self.device_id)
            .field("token", &"<redacted>")
            .field("host_name", &self.host_name)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientSignalMessage {
    Offer { sdp: String },
    Ice { candidate: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerSignalMessage {
    Answer { sdp: String },
    Ice { candidate: String },
    Error { message: String },
}

#[derive(Serialize)]
struct PairRequest<'a> {
    code: &'a str,
    device_name: &'a str,
    platform: &'a str,
}

pub struct SignalSender {
    inner: SplitSink<WebSocketStream<TlsStream<TcpStream>>, WsMessage>,
}

impl SignalSender {
    pub async fn send(&mut self, msg: &ClientSignalMessage) -> Result<(), ClientError> {
        let encoded = serde_json::to_string(msg)
            .map_err(|err| ClientError::Signaling(format!("failed to encode signal message: {err}")))?;
        self.inner
            .send(WsMessage::Text(encoded.into()))
            .await
            .map_err(|err| ClientError::Signaling(format!("failed to send signal message: {err}")))
    }

    pub async fn close(&mut self) -> Result<(), ClientError> {
        self.inner
            .close()
            .await
            .map_err(|err| ClientError::Signaling(format!("failed to close signaling socket: {err}")))
    }
}

pub struct SignalReceiver {
    inner: SplitStream<WebSocketStream<TlsStream<TcpStream>>>,
}

impl SignalReceiver {
    pub async fn recv(&mut self) -> Result<Option<ServerSignalMessage>, ClientError> {
        loop {
            let Some(item) = self.inner.next().await else {
                return Ok(None);
            };
            let msg = item.map_err(|err| {
                ClientError::Signaling(format!("signaling websocket read failed: {err}"))
            })?;
            match msg {
                WsMessage::Text(text) => {
                    let parsed: ServerSignalMessage =
                        serde_json::from_str(text.as_str()).map_err(|err| {
                            ClientError::Signaling(format!(
                                "invalid signaling message from host: {err}"
                            ))
                        })?;
                    if let ServerSignalMessage::Error { message } = &parsed {
                        if is_device_revoked_message(message) {
                            return Err(ClientError::AuthRevoked);
                        }
                    }
                    return Ok(Some(parsed));
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => return Ok(None),
                WsMessage::Binary(_) => {
                    return Err(ClientError::Signaling(
                        "unexpected binary signaling message".to_owned(),
                    ));
                }
                WsMessage::Frame(_) => continue,
            }
        }
    }
}

pub fn is_device_revoked_message(message: &str) -> bool {
    message.to_ascii_lowercase().contains("device revoked")
}

/// Calls `GET /api/v1/health` over HTTPS using either WebPKI (`None`) or a pinned SHA-256 cert.
pub async fn fetch_host_health(
    address: &str,
    port: u16,
    tls_pin: Option<&str>,
) -> Result<HostHealthInfo, ClientError> {
    let (status, body) = https_request(
        address,
        port,
        tls_pin,
        Method::GET,
        "/api/v1/health",
        None,
    )
    .await?;

    if status != StatusCode::OK {
        return Err(ClientError::Signaling(format!(
            "health check failed with HTTP {status}"
        )));
    }

    serde_json::from_slice(&body)
        .map_err(|err| ClientError::Signaling(format!("invalid health response JSON: {err}")))
}

/// Calls `POST /api/v1/pair` over HTTPS to exchange a 6-digit pairing code for a device token.
pub async fn pair_with_host(
    address: &str,
    port: u16,
    tls_pin: Option<&str>,
    code: &str,
    device_name: &str,
    platform: &str,
) -> Result<PairResult, ClientError> {
    let payload = serde_json::to_vec(&PairRequest {
        code,
        device_name,
        platform,
    })
    .map_err(|err| ClientError::Signaling(format!("failed to encode pair request: {err}")))?;

    let (status, body) = https_request(
        address,
        port,
        tls_pin,
        Method::POST,
        "/api/v1/pair",
        Some(Bytes::from(payload)),
    )
    .await?;

    if status != StatusCode::OK {
        return Err(ClientError::Signaling(format!(
            "pairing rejected with HTTP {status}"
        )));
    }

    serde_json::from_slice(&body)
        .map_err(|err| ClientError::Signaling(format!("invalid pair response JSON: {err}")))
}

/// Opens an authenticated TLS WebSocket to `/api/v1/signal/ws` sending `Authorization: Bearer`.
///
/// Maps HTTP `401 Unauthorized` responses to `ClientError::AuthRevoked`.
pub async fn connect_signal_ws(
    address: &str,
    port: u16,
    tls_pin: Option<&str>,
    token: &str,
) -> Result<(SignalSender, SignalReceiver), ClientError> {
    let clean_addr = normalize_address(address)?;
    if port == 0 {
        return Err(ClientError::Config("port must be greater than 0".to_owned()));
    }
    let trimmed_token = token.trim();
    if trimmed_token.is_empty()
        || trimmed_token
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err(ClientError::Config("bearer token is invalid".to_owned()));
    }

    let authority = format_authority(clean_addr, port);
    let url = format!("wss://{authority}/api/v1/signal/ws");
    let mut request = url
        .into_client_request()
        .map_err(|err| ClientError::Config(format!("invalid signaling WebSocket URL: {err}")))?;
    let auth_header = HeaderValue::from_str(&format!("Bearer {trimmed_token}"))
        .map_err(|_| ClientError::Config("bearer token contains invalid header bytes".to_owned()))?;
    request.headers_mut().insert(AUTHORIZATION, auth_header);

    let tls_stream = connect_tls(clean_addr, port, tls_pin).await?;
    let ws_result = timeout(
        HTTP_TIMEOUT,
        tokio_tungstenite::client_async(request, tls_stream),
    )
    .await;

    let (ws_stream, _response) = match ws_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(WsError::Http(resp))) => {
            if resp.status() == StatusCode::UNAUTHORIZED {
                return Err(ClientError::AuthRevoked);
            }
            return Err(ClientError::Signaling(format!(
                "signaling websocket rejected with HTTP {}",
                resp.status()
            )));
        }
        Ok(Err(WsError::Io(io_err))) => return Err(map_io_or_rustls_error(io_err)),
        Ok(Err(err)) => {
            return Err(ClientError::Signaling(format!(
                "signaling websocket handshake failed: {err}"
            )));
        }
        Err(_) => {
            return Err(ClientError::Signaling(
                "signaling websocket handshake timed out".to_owned(),
            ));
        }
    };

    let (sink, stream) = ws_stream.split();
    Ok((SignalSender { inner: sink }, SignalReceiver { inner: stream }))
}

async fn connect_tls(
    clean_addr: &str,
    port: u16,
    tls_pin: Option<&str>,
) -> Result<TlsStream<TcpStream>, ClientError> {
    let server_name = server_name_for_address(clean_addr)?;
    let tls_config = build_rustls_client_config(tls_pin)?;
    let connector = TlsConnector::from(tls_config);

    let connected = timeout(HTTP_TIMEOUT, async {
        let tcp = TcpStream::connect((clean_addr, port))
            .await
            .map_err(|err| {
                ClientError::Io(format!("failed to connect to {clean_addr}:{port}: {err}"))
            })?;
        connector
            .connect(server_name, tcp)
            .await
            .map_err(map_io_or_rustls_error)
    })
    .await;

    match connected {
        Ok(result) => result,
        Err(_) => Err(ClientError::Tls("TLS connection timed out".to_owned())),
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn disarm(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.0.take()
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn https_request(
    address: &str,
    port: u16,
    tls_pin: Option<&str>,
    method: Method,
    path: &str,
    json_body: Option<Bytes>,
) -> Result<(StatusCode, Bytes), ClientError> {
    let clean_addr = normalize_address(address)?;
    if port == 0 {
        return Err(ClientError::Config("port must be greater than 0".to_owned()));
    }
    let authority = format_authority(clean_addr, port);
    let host_header = HeaderValue::from_str(&authority)
        .map_err(|_| ClientError::Config("invalid Host header value".to_owned()))?;

    let tls_stream = connect_tls(clean_addr, port, tls_pin).await?;

    let exchange = timeout(HTTP_TIMEOUT, async {
        let (mut sender, conn) = http1::handshake(TokioIo::new(tls_stream))
            .await
            .map_err(|err| ClientError::Signaling(format!("HTTP handshake failed: {err}")))?;

        let mut driver = AbortOnDrop(Some(tokio::spawn(async move {
            if let Err(err) = conn.await {
                tracing::debug!(error = %err, "HTTPS client connection closed");
            }
        })));

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host_header);
        let body = match json_body {
            Some(bytes) => {
                builder = builder.header(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                Full::new(bytes)
            }
            None => Full::new(Bytes::new()),
        };

        let request = builder
            .body(body)
            .map_err(|err| ClientError::Config(format!("failed to build HTTP request: {err}")))?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|err| ClientError::Signaling(format!("HTTP request failed: {err}")))?;
        let status = response.status();
        let collected = Limited::new(response.into_body(), MAX_HTTP_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|err| {
                ClientError::Signaling(format!("failed to read HTTP response body: {err}"))
            })?;
        drop(sender);
        if let Some(handle) = driver.disarm() {
            let _ = handle.await;
        }
        Ok::<_, ClientError>((status, collected.to_bytes()))
    })
    .await;

    match exchange {
        Ok(result) => result,
        Err(_) => Err(ClientError::Signaling("HTTPS request timed out".to_owned())),
    }
}
