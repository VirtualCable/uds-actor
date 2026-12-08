use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use axum::{
    Extension, Router,
    body::Body,
    extract::{
        ConnectInfo,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use socket2::{Domain, Socket, Type};
use tokio::{
    sync::{broadcast, mpsc},
    try_join,
};

use crate::{
    log,
    sync::OnceSignal,
    tls::{CertificateInfo, certool},
    ws::{
        request_tracker::{RequestTracker, spawn_cleanup_task},
        types::{Close, Ping, Pong, RpcEnvelope, RpcMessage},
    },
};

mod routes;

#[derive(Clone)]
pub struct ServerContext {
    pub to_ws: mpsc::Sender<RpcEnvelope<RpcMessage>>,
    pub from_ws: broadcast::Sender<RpcEnvelope<RpcMessage>>,
    pub tracker: RequestTracker,
}

#[derive(Clone)]
struct ServerStartInfo {
    pub cert_info: CertificateInfo,
    pub port: u16,
    pub workers_to_wsclient: Arc<tokio::sync::Mutex<mpsc::Receiver<RpcEnvelope<RpcMessage>>>>, // unique receiver
    pub wsclient_to_workers: broadcast::Sender<RpcEnvelope<RpcMessage>>, // WS client → workers
    pub tracker: RequestTracker,
    pub stop: OnceSignal,
    pub secret: String,
    pub ciphers: Option<String>,
}

#[derive(Clone)]
pub struct ServerState {
    pub workers_to_wsclient: Arc<tokio::sync::Mutex<mpsc::Receiver<RpcEnvelope<RpcMessage>>>>,
    pub wsclient_to_workers: broadcast::Sender<RpcEnvelope<RpcMessage>>,
    pub tracker: RequestTracker,
    pub stop: OnceSignal,
    pub secret: String,
    pub is_ws_active: Arc<AtomicBool>,
}

impl From<&ServerStartInfo> for ServerState {
    fn from(info: &ServerStartInfo) -> Self {
        ServerState {
            workers_to_wsclient: info.workers_to_wsclient.clone(),
            wsclient_to_workers: info.wsclient_to_workers.clone(),
            tracker: info.tracker.clone(),
            stop: info.stop.clone(),
            secret: info.secret.clone(),
            is_ws_active: Arc::new(AtomicBool::new(false)),
        }
    }
}

// Releases the ws_active flag on drop. The flag is CLAIMED (set) atomically
// by the ws handler before the upgrade starts; this guard only releases it,
// so check-and-set can never interleave between two concurrent upgrades.
struct WsActiveGuard {
    ws_active: Arc<AtomicBool>,
}

impl WsActiveGuard {
    fn new(ws_active: Arc<AtomicBool>) -> Self {
        WsActiveGuard { ws_active }
    }
}

impl Drop for WsActiveGuard {
    fn drop(&mut self) {
        self.ws_active.store(false, Ordering::Relaxed);
    }
}

/// Logs a peer-manufacturable warning within the small peer budget
/// (`log_forward::peer_warn_allow`, 5/60s): these events can be manufactured
/// at will by unauthenticated peers (network or local), so beyond the budget
/// they are logged at debug level (never forwarded) instead of spending the
/// shared forwarding budget that genuine failures rely on.
fn log_peer_warning(message: String) {
    if crate::log_forward::peer_warn_allow() {
        log::warn!("{}", message);
    } else {
        log::debug!("{}", message);
    }
}

/// Middleware for verifying the secret in the path
async fn check_secret_middleware(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(state): Extension<ServerState>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, axum::http::StatusCode> {
    let path = req.uri().path();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.first() {
        Some(&"") => {} // Root path, allow
        Some(&"actor") => {
            if segments.get(1).map(|s| s == &state.secret) != Some(true) {
                log_peer_warning("Invalid or missing secret in actor request".to_string());
                return Err(StatusCode::FORBIDDEN);
            }
        }
        Some(&"ws") if addr.ip().is_loopback() => {
            // Allow /ws from localhost without secret, since it's only used for WebSocket upgrade and we have additional checks there
        }
        Some(_) => {
            log_peer_warning(format!("Invalid path: {:?}", segments));
            return Err(StatusCode::NOT_FOUND);
        }
        None => unreachable!("split() always yields at least one element"),
    }

    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert("Actor-Version", HeaderValue::from_static("1.0"));
    Ok(response)
}

/// Message kinds a local WebSocket client is allowed to originate.
///
/// The client asks for login/logout, reports logs and answers server requests;
/// everything else (`PreConnect`, `LogoffRequest`, `MessageRequest`,
/// `ScreenshotRequest`, `ScriptExecRequest`, `UUidRequest`) is a *broker ->
/// service* directive that must only enter through the secret-authenticated
/// HTTP routes. Id-bearing responses are consumed by the request tracker before
/// this check, so they are unaffected.
fn is_client_originated(msg: &RpcMessage) -> bool {
    matches!(
        msg,
        RpcMessage::LoginRequest(_)
            | RpcMessage::LogoutRequest(_)
            | RpcMessage::LogRequest(_)
            | RpcMessage::Ping(_)
            | RpcMessage::Pong(_)
            | RpcMessage::Close(_)
    )
}

async fn ws_handler(ws: WebSocketUpgrade, Extension(state): Extension<ServerState>) -> Response {
    // Bound what a peer may send. Every inbound message is cloned once per
    // subscribed worker and retained in the broadcast ring, so tungstenite's
    // 64 MiB message / 16 MiB frame defaults let a loopback peer grow this
    // process's resident set by gigabytes without any credential. The largest
    // legitimate client-originated message is a session-lifecycle notification
    // or a log line (a few hundred bytes); both limits are enforced on the
    // read path only, so our own outbound frames are unaffected.
    let ws = ws.max_message_size(1 << 20).max_frame_size(1 << 20);

    // Claim the single client slot atomically: check-and-set must be ONE
    // operation, otherwise two concurrent upgrades both pass the check and
    // share the broker message stream between live sockets.
    let ws_active = state.is_ws_active.clone();
    if ws_active
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        log::warn!("WebSocket connection attempt while another is active");
        return (StatusCode::CONFLICT, "Another WebSocket client is active").into_response();
    }

    let wsclient_to_workers = state.wsclient_to_workers.clone();
    let stop = state.stop.clone();

    // If the upgrade itself fails the on_upgrade callback never runs, so the
    // claimed slot must be released here or no client could ever connect again.
    ws.on_failed_upgrade({
        let ws_active = ws_active.clone();
        move |e| {
            log::warn!("WebSocket upgrade failed: {e}");
            ws_active.store(false, Ordering::SeqCst);
        }
    })
    .on_upgrade(move |socket| {
        websocket_loop(
            socket,
            state.workers_to_wsclient,
            wsclient_to_workers,
            stop,
            ws_active,
            state.tracker.clone(),
        )
    })
}

pub async fn websocket_loop(
    socket: WebSocket,
    to_ws: Arc<tokio::sync::Mutex<mpsc::Receiver<RpcEnvelope<RpcMessage>>>>,
    from_ws: broadcast::Sender<RpcEnvelope<RpcMessage>>,
    stop: OnceSignal,
    ws_active: Arc<AtomicBool>,
    tracker: RequestTracker,
) {
    let _guard = WsActiveGuard::new(ws_active.clone());
    let (mut ws_sender, mut ws_receiver) = socket.split();

    // Task A: WS client → workers
    let mut tx_task = {
        let wsclient_to_workers = from_ws.clone();
        tokio::spawn(async move {
            let mut closed = false;
            // Per-connection frame budget: peer frames share the broadcast ring
            // with secret-authenticated broker directives, and a peer that
            // sends faster than a busy worker consumes makes it skip messages
            // (Lagged), silently dropping broker commands. The legitimate
            // client sends a handful of frames per session plus keep-alives
            // (seconds apart), so a 32-frame burst with 2/s refill is orders of
            // magnitude above real traffic; exhausting it drops the connection,
            // which also frees the slot for the legitimate client.
            let mut peer_tokens: f32 = 32.0;
            let mut last_refill = std::time::Instant::now();
            while let Some(Ok(msg)) = ws_receiver.next().await {
                log::debug!("WS client sent message: {:?}", msg);
                let env = match msg {
                    Message::Text(txt) => {
                        log::debug!("WS Text: {}", txt);
                        if let Ok(env) = serde_json::from_str::<RpcEnvelope<RpcMessage>>(&txt) {
                            log::debug!("Parsed WS JSON: {:?}", env);
                            env
                        } else {
                            log::warn!("Invalid WS JSON: {txt}");
                            continue;
                        }
                    }
                    Message::Ping(data) => RpcEnvelope {
                        id: None,
                        msg: RpcMessage::Ping(Ping(data.to_vec())),
                    },
                    Message::Pong(data) => RpcEnvelope {
                        id: None,
                        msg: RpcMessage::Pong(Pong(data.to_vec())),
                    },
                    // Not sent to us by client, but handle gracefully
                    Message::Close(_) => {
                        closed = true;
                        RpcEnvelope {
                            id: None,
                            msg: RpcMessage::Close(Close),
                        }
                    }
                    Message::Binary(_) => {
                        log::warn!("Unexpected binary");
                        continue;
                    }
                };

                if let Some(id) = env.id
                    && tracker.resolve_ok(id, env.msg.clone()).await.is_ok()
                {
                    // Resolved internally, do not forward
                    log::debug!("Resolved internal request id {}", id);
                    continue;
                }

                // Peer frame budget: refill 2/s up to the 32-frame burst.
                let now = std::time::Instant::now();
                peer_tokens = (peer_tokens
                    + now.duration_since(last_refill).as_secs_f32() * 2.0)
                    .min(32.0);
                last_refill = now;
                if peer_tokens < 1.0 {
                    log_peer_warning(
                        "WebSocket peer exceeded its frame budget; dropping connection"
                            .to_string(),
                    );
                    break;
                }
                peer_tokens -= 1.0;

                // Broker directives must not arrive over this socket: the
                // service treats everything forwarded here as authorized.
                if !is_client_originated(&env.msg) {
                    log::warn!(
                        "Rejecting message not allowed from a WebSocket client: {:?}",
                        env.msg
                    );
                    continue;
                }

                // Not resolved, forward to workers

                if let Err(e) = wsclient_to_workers.send(env) {
                    log::warn!("Failed to broadcast WS->workers: {e}");
                    break;
                }
            }
            // Send Close to workers
            if !closed {
                let _ = wsclient_to_workers.send(RpcEnvelope {
                    id: None,
                    msg: RpcMessage::Close(Close),
                });
            }
            log::info!("WebSocket receiver task ended");
        })
    };

    // Task B: workers → WS client
    let mut rx_task = {
        let workers_rx = to_ws.clone();
        tokio::spawn(async move {
            loop {
                let msg_opt = { workers_rx.lock().await.recv().await };
                let Some(env) = msg_opt else { break };

                match serde_json::to_string(&env) {
                    Ok(txt) => {
                        // Bound the forward: a peer that stops reading (full TCP
                        // window, hung client) must not stall the whole
                        // workers->client pipeline forever. On timeout, treat it
                        // as a stalled peer and drop the slot (aborting Task A
                        // below releases the workers).
                        let send = ws_sender.send(Message::Text(txt.into()));
                        if tokio::time::timeout(std::time::Duration::from_secs(10), send)
                            .await
                            .map(|r| r.is_err())
                            .unwrap_or(true)
                        {
                            log::warn!("Dropping stalled WebSocket client (send timed out)");
                            break;
                        }
                    }
                    Err(e) => log::warn!("Failed to serialize RpcEnvelope: {e}"),
                }
            }
        })
    };

    tokio::select! {
        _ = &mut tx_task => { rx_task.abort(); }
        _ = &mut rx_task => { tx_task.abort(); }
        _ = stop.wait() => {
            log::info!("Stopping WebSocket loop");
            tx_task.abort();
            rx_task.abort();
        }
    }
    ws_active.store(false, Ordering::SeqCst);
}

/// Redact the per-boot secret from a request path for debug logging.
/// Broker callbacks are `/actor/{secret}/{action}`; replace the secret segment so
/// the credential never lands in logs/stderr, even in debug builds.
#[cfg(debug_assertions)]
fn redact_actor_secret(path: &str) -> String {
    let mut segments: Vec<&str> = path.split('/').collect();
    // "/actor/<secret>/action" -> ["", "actor", "<secret>", "action"]
    if segments.len() >= 3 && segments[1] == "actor" {
        segments[2] = "<redacted>";
    }
    segments.join("/")
}

/// Main server function
async fn server(config: &ServerStartInfo) -> Result<()> {
    log::debug!("Initializing server {}", config.port);
    let state = ServerState::from(config);

    let mut cert_info = config.cert_info.clone();
    // If certificate info from broker doesn't have ciphers, use the ones from our config
    if cert_info.ciphers.is_none() {
        cert_info.ciphers = config.ciphers.clone();
    }

    let tls_config = certool::rustls_config_from_pem(cert_info)?;
    log::debug!("TLS configuration loaded");

    let handle = axum_server::Handle::new();
    let handle_stop = config.stop.clone();

    let app = Router::new()
        .merge(routes::routes())
        .route("/ws", get(ws_handler))
        .route_layer(middleware::from_fn(check_secret_middleware));

    // Create A DEBUG build with request/response logging, but not in release to avoid overhead and potential sensitive data in logs
    #[cfg(debug_assertions)]
    use tower_http::trace::TraceLayer;

    #[cfg(debug_assertions)]
    let app = app.layer(
        TraceLayer::new_for_http()
            .on_request(|req: &Request<_>, _span: &tracing::Span| {
                // Redact the per-boot secret (second segment of /actor/{secret}/...)
                // so debug request logging never writes the credential to log/stderr.
                log::info!(
                    "--> {} {}",
                    req.method(),
                    redact_actor_secret(req.uri().path())
                );
            })
            .on_response(
                |res: &Response<_>, latency: std::time::Duration, _span: &tracing::Span| {
                    log::info!("<-- {} (took {:?})", res.status(), latency);
                },
            )
            .on_failure(
                |err: _, latency: std::time::Duration, _span: &tracing::Span| {
                    log::error!("!! error={:?} latency={:?}", err, latency);
                },
            ),
    );
    // TODO until here, join app also :)

    let app = app.layer(Extension(state));

    tokio::spawn({
        let handle = handle.clone();
        async move {
            handle_stop.wait().await;
            log::info!("Stop signal received, shutting down server...");
            handle.graceful_shutdown(None);
        }
    });

    fn bind_ipv6_only(port: u16) -> std::io::Result<std::net::TcpListener> {
        let socket = Socket::new(Domain::IPV6, Type::STREAM, None)?;
        socket.set_only_v6(true)?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port).into())?;
        socket.listen(128)?;
        Ok(socket.into())
    }

    let listener_v4: std::net::TcpListener =
        std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.port))?;
    listener_v4.set_nonblocking(true)?;

    let listener_v6 = bind_ipv6_only(config.port)?;
    listener_v6.set_nonblocking(true)?;

    let svc = app.into_make_service_with_connect_info::<SocketAddr>();

    let server_v4 = axum_server::from_tcp_rustls(listener_v4, tls_config.clone())?
        .handle(handle.clone())
        .serve(svc.clone());

    let server_v6 = axum_server::from_tcp_rustls(listener_v6, tls_config)?
        .handle(handle)
        .serve(svc);

    try_join!(server_v4, server_v6)?;
    Ok(())
}

// Creates and starts the server, returning a handle to interact with it
//
pub async fn start_server(
    cert_info: CertificateInfo,
    stop: OnceSignal,
    secret: String,
    port: Option<u16>,
    ciphers: Option<String>,
) -> Result<(ServerContext, tokio::task::JoinHandle<()>)> {
    // Create channels
    let (to_ws, from_workers) = mpsc::channel::<RpcEnvelope<RpcMessage>>(128);
    let (from_ws, _) = broadcast::channel::<RpcEnvelope<RpcMessage>>(128);
    let tracker = RequestTracker::new();
    // Expire timed-out pending requests (and notify their waiters) while the
    // server runs; the task stops with the server's stop signal.
    spawn_cleanup_task(tracker.clone(), stop.clone());

    // Armar ServerInfo
    let info = ServerStartInfo {
        cert_info,
        port: port.unwrap_or(crate::consts::UDS_PORT),
        workers_to_wsclient: Arc::new(tokio::sync::Mutex::new(from_workers)),
        wsclient_to_workers: from_ws.clone(),
        tracker: tracker.clone(),
        stop: stop.clone(),
        secret,
        ciphers,
    };

    // Launch the server task
    let handle = tokio::spawn(async move {
        if let Err(e) = server(&info).await {
            log::error!("Server failed: {e}");
            // Signal stop to main task, because we cannot continue without the server
            stop.set();
        }
    });

    Ok((
        ServerContext {
            to_ws,
            from_ws,
            tracker,
        },
        handle,
    ))
}

#[cfg(test)]
mod tests;

// +-------------------+                       +-------------------+
// |   WebSocket       |                       |      Workers      |
// |   Client          |                       |                   |
// +---------+---------+                       +---------+---------+
//           |                                           ^
//           | WS → Workers (broadcast)                  |
//           |                                           |
//           v                                           |
// +-------------------+                       +-------------------+
// | wsclient_to_workers |  broadcast::Sender  | wsclient_to_workers |
// | (fan-out channel)   | ------------------> |   .subscribe()      |
// +-------------------+                       +-------------------+

// +-------------------+                       +-------------------+
// | workers_to_wsclient | mpsc::Sender        | workers_to_wsclient |
// | (fan-in channel)    | <------------------ |   mpsc::Receiver    |
// +-------------------+                       +-------------------+
//           ^                                           |
//           | Workers → WS (mpsc)                       |
//           |                                           v
// +---------+---------+                       +---------+---------+
// |   WebSocket       |                       |   WebSocket       |
// |   Client          |                       |   Loop (server)   |
// +-------------------+                       +-------------------+
