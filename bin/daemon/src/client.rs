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
use crate::icon::IconCache;
use crate::notification::NotificationPayload;
use crate::protocol::{
    ActionMessage, ExpiredMessage, Message, MessageType, ResolvedMessage, ServerInfoMessage,
};

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(30);
const GRACE_PERIOD: Duration = Duration::from_secs(2);
/// How long the settings window's Test button waits for a handshake.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Spawns a WebSocket client task that reconnects automatically.
/// Returns a handle that can be used to shut down the client.
pub fn spawn_client(
    url: String,
    secret: String,
    client_name: String,
    server_label: String,
    icons: IconCache,
    event_proxy: EventLoopProxy<AppEvent>,
) -> ClientHandle {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let connected = Arc::new(AtomicBool::new(false));

    let server_key = url.clone();
    let handle = tokio::spawn(client_loop(
        Server {
            url,
            secret,
            client_name,
            server_label,
            icons,
            event_proxy,
        },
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

/// Dropping the handle stops the client at once: aborting the task (rather
/// than letting it notice its closed channels) means a client being replaced
/// can't report a late "disconnected" for its URL after the new one connects.
impl Drop for ClientHandle {
    fn drop(&mut self) {
        self._task.abort();
    }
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

/// One server a client talks to, and where what it receives goes.
struct Server {
    url: String,
    secret: String,
    client_name: String,
    server_label: String,
    icons: IconCache,
    event_proxy: EventLoopProxy<AppEvent>,
}

async fn client_loop(
    server: Server,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    mut action_rx: mpsc::UnboundedReceiver<ActionMessage>,
    connected: Arc<AtomicBool>,
) {
    let Server {
        url,
        server_label,
        event_proxy,
        ..
    } = &server;
    let mut backoff = MIN_BACKOFF;

    loop {
        if shutdown.try_recv().is_ok() {
            info!("Client for {} shutting down", server_label);
            return;
        }

        let err_msg: Option<String> =
            match connect_and_run(&server, &mut action_rx, &connected).await {
                Ok(()) => {
                    info!("Disconnected from {}", server_label);
                    backoff = MIN_BACKOFF;
                    // Clean disconnect (server closed, shutdown, etc.) — no error to surface.
                    None
                }
                Err(e) => {
                    let formatted = format!("{:#}", e);
                    // Only a session that actually came up can be "lost"; a
                    // failed handshake on a retry is still a failure to connect.
                    let was_connected = connected.load(Ordering::Relaxed);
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
    server: &Server,
    action_rx: &mut mpsc::UnboundedReceiver<ActionMessage>,
    connected: &AtomicBool,
) -> anyhow::Result<()> {
    let Server {
        url,
        secret,
        client_name,
        server_label,
        icons,
        event_proxy,
    } = server;
    let server_url = url.clone();
    let request = handshake_request(url, secret, client_name)?;
    let (ws_stream, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| anyhow::anyhow!(describe_connect_error(&e)))?;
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
                        // Awaited here, not spawned: notifications reach
                        // the window in the order the server sent them.
                        handle_message(&text, &server_url, server_label, icons, event_proxy).await;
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

/// Builds the authenticated WebSocket handshake request.
///
/// tungstenite fills in handshake headers automatically when given a bare
/// URL, but because we attach custom headers (Authorization, X-Client-Name)
/// we pass a full Request — which means WE are responsible for every
/// required header, including Host. Omitting it causes tungstenite to reject
/// the request with "Missing, duplicated or incorrect header host".
fn handshake_request(
    url: &str,
    secret: &str,
    client_name: &str,
) -> anyhow::Result<tungstenite::http::Request<()>> {
    let uri: tungstenite::http::Uri = url
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid server URL {:?}: {}", url, e))?;
    let host = uri
        .authority()
        .ok_or_else(|| anyhow::anyhow!("server URL {:?} has no host", url))?
        .as_str()
        .to_string();

    Ok(tungstenite::http::Request::builder()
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
        .body(())?)
}

/// Explains a failed handshake in the user's terms. A 401 means the server
/// is reachable but does not accept the secret, which is the one failure
/// the user can fix from the settings form, so it gets its own wording.
pub fn describe_connect_error(e: &tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Http(resp)
            if resp.status() == tungstenite::http::StatusCode::UNAUTHORIZED =>
        {
            "Secret rejected by server (401 Unauthorized)".to_string()
        }
        other => other.to_string(),
    }
}

/// One-off check that `url` accepts `secret`: performs the WebSocket
/// handshake and closes the connection straight away. Used by the settings
/// window's Test button, so it never touches the running clients.
pub async fn test_connection(url: &str, secret: &str, client_name: &str) -> Result<(), String> {
    let request = handshake_request(url, secret, client_name).map_err(|e| format!("{e:#}"))?;
    match tokio::time::timeout(TEST_TIMEOUT, tokio_tungstenite::connect_async(request)).await {
        Err(_) => Err(format!(
            "No answer from server within {}s",
            TEST_TIMEOUT.as_secs()
        )),
        Ok(Err(e)) => Err(describe_connect_error(&e)),
        Ok(Ok((mut ws, _))) => {
            let _ = ws.close(None).await;
            Ok(())
        }
    }
}

async fn handle_message(
    text: &str,
    server_url: &str,
    server_label: &str,
    icons: &IconCache,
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
                Ok(mut payload) => {
                    icons.resolve(&mut payload).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use cross_notifier_core::{CoreState, router};
    use tokio::net::TcpListener;

    const SECRET: &str = "right-secret";

    /// Starts the real server router on a free port and returns its WS URL.
    async fn spawn_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(CoreState::new(SECRET)))
                .await
                .unwrap();
        });
        format!("ws://{addr}/ws")
    }

    #[tokio::test]
    async fn test_connection_accepts_the_right_secret() {
        let url = spawn_server().await;
        assert_eq!(test_connection(&url, SECRET, "test").await, Ok(()));
    }

    #[tokio::test]
    async fn test_connection_names_a_rejected_secret() {
        let url = spawn_server().await;
        let err = test_connection(&url, "wrong-secret", "test")
            .await
            .unwrap_err();
        assert_eq!(err, "Secret rejected by server (401 Unauthorized)");
    }

    #[tokio::test]
    async fn test_connection_reports_an_unreachable_server() {
        // Bind then drop, so the port is very likely closed.
        let addr = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let err = test_connection(&format!("ws://{addr}/ws"), SECRET, "test")
            .await
            .unwrap_err();
        assert!(!err.contains("Secret rejected"), "{err}");
    }

    #[tokio::test]
    async fn test_connection_rejects_a_url_without_host() {
        let err = test_connection("not a url", SECRET, "test")
            .await
            .unwrap_err();
        assert!(err.contains("invalid server URL"), "{err}");
    }
}
