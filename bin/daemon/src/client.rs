// WebSocket client with automatic reconnection.
// Connects to a remote notification server, authenticates via Bearer token,
// and forwards notifications to the main thread via EventLoopProxy.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tracing::{error, info, warn};
use winit::event_loop::EventLoopProxy;

use crate::app::AppEvent;
use crate::notification::NotificationPayload;
use crate::protocol::{
    ActionMessage, ExpiredMessage, Message, MessageType, ResolvedMessage, ServerInfoMessage,
};

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(30);
const GRACE_PERIOD: Duration = Duration::from_secs(2);

/// Spawns a WebSocket client task that reconnects automatically.
/// Returns a handle that can be used to shut down the client.
pub fn spawn_client(
    url: String,
    secret: String,
    client_name: String,
    server_label: String,
    event_proxy: EventLoopProxy<AppEvent>,
) -> ClientHandle {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let connected = Arc::new(AtomicBool::new(false));

    let server_key = url.clone();
    let handle = tokio::spawn(client_loop(
        url,
        secret,
        client_name,
        server_label.clone(),
        event_proxy,
        shutdown_rx,
        action_rx,
        connected.clone(),
    ));

    ClientHandle {
        server_key,
        action_tx,
        connected,
        _shutdown: shutdown_tx,
        _task: handle,
    }
}

pub struct ClientHandle {
    /// Stable URL identity of the server this handle talks to.
    server_key: String,
    /// Sends action resolutions to the client task, which writes them to the
    /// live WebSocket sink.
    action_tx: mpsc::UnboundedSender<ActionMessage>,
    /// Whether the underlying WebSocket is currently connected. Callers gate
    /// `try_send_action` on this so they can fall back to local execution.
    connected: Arc<AtomicBool>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
    _task: tokio::task::JoinHandle<()>,
}

impl ClientHandle {
    /// True if this handle talks to the server with the given stable URL key.
    pub fn matches_server(&self, server_key: &str) -> bool {
        self.server_key == server_key
    }

    /// Attempts to resolve an exclusive notification server-side by sending an
    /// `ActionMessage` over the live WebSocket. Returns `false` when the client
    /// is not currently connected, in which case the caller should execute the
    /// action locally instead (mirrors the Go daemon's `SendAction` fallback).
    pub fn try_send_action(&self, notification_id: &str, action_index: usize) -> bool {
        if !self.connected.load(Ordering::Relaxed) {
            return false;
        }
        self.action_tx
            .send(ActionMessage {
                notification_id: notification_id.to_string(),
                action_index,
            })
            .is_ok()
    }
}

#[allow(clippy::too_many_arguments)]
async fn client_loop(
    url: String,
    secret: String,
    client_name: String,
    server_label: String,
    event_proxy: EventLoopProxy<AppEvent>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    mut action_rx: mpsc::UnboundedReceiver<ActionMessage>,
    connected: Arc<AtomicBool>,
) {
    let mut backoff = MIN_BACKOFF;
    let mut was_connected = false;

    loop {
        if shutdown.try_recv().is_ok() {
            info!("Client for {} shutting down", server_label);
            return;
        }

        let err_msg: Option<String> = match connect_and_run(
            &url,
            &secret,
            &client_name,
            &server_label,
            &event_proxy,
            &mut action_rx,
            &connected,
        )
        .await
        {
            Ok(()) => {
                info!("Disconnected from {}", server_label);
                backoff = MIN_BACKOFF;
                // Clean disconnect (server closed, shutdown, etc.) — no error to surface.
                None
            }
            Err(e) => {
                let formatted = format!("{:#}", e);
                if was_connected {
                    tokio::time::sleep(GRACE_PERIOD).await;
                    warn!("Connection to {} lost: {}", server_label, formatted);
                } else {
                    warn!("Failed to connect to {}: {}", server_label, formatted);
                }
                Some(formatted)
            }
        };

        // Mark disconnected so queued actions fall back to local execution
        // until we reconnect.
        connected.store(false, Ordering::Relaxed);
        was_connected = true;
        let _ = event_proxy.send_event(AppEvent::ConnectionStatus {
            server_url: url.clone(),
            connected: false,
            error: err_msg,
        });

        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = &mut shutdown => {
                info!("Client for {} shutting down during backoff", server_label);
                return;
            }
        }

        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn connect_and_run(
    url: &str,
    secret: &str,
    client_name: &str,
    server_label: &str,
    event_proxy: &EventLoopProxy<AppEvent>,
    action_rx: &mut mpsc::UnboundedReceiver<ActionMessage>,
    connected: &AtomicBool,
) -> anyhow::Result<()> {
    let server_url = url.to_string();
    // Parse the URL so we can derive the Host header. tungstenite fills in
    // handshake headers automatically when given a bare URL, but because we
    // attach custom headers (Authorization, X-Client-Name) we pass a full
    // Request — which means WE are responsible for every required header,
    // including Host. Omitting it causes tungstenite to reject the request
    // with "Missing, duplicated or incorrect header host".
    let uri: tungstenite::http::Uri = url
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid server URL {:?}: {}", url, e))?;
    let host = uri
        .authority()
        .ok_or_else(|| anyhow::anyhow!("server URL {:?} has no host", url))?
        .as_str()
        .to_string();

    let request = tungstenite::http::Request::builder()
        .uri(url)
        .header("Host", host)
        .header("Authorization", format!("Bearer {}", secret))
        .header("X-Client-Name", client_name)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())?;

    let (ws_stream, _) = tokio_tungstenite::connect_async(request).await?;
    let (mut write, mut read) = ws_stream.split();

    info!("Connected to {}", server_label);
    connected.store(true, Ordering::Relaxed);
    let _ = event_proxy.send_event(AppEvent::ConnectionStatus {
        server_url: url.to_string(),
        connected: true,
        error: None,
    });

    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.tick().await; // consume immediate tick

    loop {
        tokio::select! {
            msg = read.next() => {
                match msg {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        handle_message(&text, &server_url, server_label, event_proxy);
                    }
                    Some(Ok(tungstenite::Message::Ping(data))) => {
                        let _ = write.send(tungstenite::Message::Pong(data)).await;
                    }
                    Some(Ok(tungstenite::Message::Close(_))) | None => {
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        return Err(e.into());
                    }
                    _ => {}
                }
            }
            _ = ping_interval.tick() => {
                if let Err(e) = write.send(tungstenite::Message::Ping(vec![].into())).await {
                    return Err(e.into());
                }
            }
            action = action_rx.recv() => {
                match action {
                    Some(am) => match Message::encode(MessageType::Action, &am) {
                        Ok(text) => {
                            if let Err(e) = write.send(tungstenite::Message::Text(text.into())).await {
                                return Err(e.into());
                            }
                        }
                        Err(e) => warn!("Failed to encode action for {}: {}", server_label, e),
                    },
                    // All senders dropped — the app is tearing this client down.
                    None => return Ok(()),
                }
            }
        }
    }
}

fn handle_message(
    text: &str,
    server_url: &str,
    server_label: &str,
    event_proxy: &EventLoopProxy<AppEvent>,
) {
    let msg = match Message::decode(text) {
        Ok(m) => m,
        Err(e) => {
            error!("Failed to decode message from {}: {}", server_label, e);
            return;
        }
    };

    match msg.msg_type {
        MessageType::Notification => {
            match serde_json::from_value::<NotificationPayload>(msg.data) {
                Ok(payload) => {
                    let _ = event_proxy.send_event(AppEvent::IncomingNotification {
                        server_key: server_url.to_string(),
                        server_label: server_label.to_string(),
                        payload,
                    });
                }
                Err(e) => {
                    error!("Failed to parse notification from {}: {}", server_label, e);
                }
            }
        }
        MessageType::Resolved => match serde_json::from_value::<ResolvedMessage>(msg.data) {
            Ok(resolved) => {
                let _ = event_proxy.send_event(AppEvent::NotificationResolved {
                    server_key: server_url.to_string(),
                    resolved,
                });
            }
            Err(e) => {
                error!(
                    "Failed to parse resolved message from {}: {}",
                    server_label, e
                );
            }
        },
        MessageType::Expired => match serde_json::from_value::<ExpiredMessage>(msg.data) {
            Ok(expired) => {
                let _ = event_proxy.send_event(AppEvent::NotificationExpired {
                    server_key: server_url.to_string(),
                    expired,
                });
            }
            Err(e) => {
                error!(
                    "Failed to parse expired message from {}: {}",
                    server_label, e
                );
            }
        },
        MessageType::Action => {
            warn!("Unexpected action message from server {}", server_label);
        }
        MessageType::ServerInfo => match serde_json::from_value::<ServerInfoMessage>(msg.data) {
            Ok(info) => {
                let _ = event_proxy.send_event(AppEvent::ServerInfoReceived {
                    server_url: server_url.to_string(),
                    info,
                });
            }
            Err(e) => {
                error!("Failed to parse server-info from {}: {}", server_label, e);
            }
        },
    }
}
