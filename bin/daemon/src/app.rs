// Application state and event types.
// Bridges the async tokio world (WebSocket, HTTP) with the synchronous winit event loop.

use chrono::{DateTime, Utc};

use crate::dnd::DndChoice;
use crate::notification::NotificationPayload;
use crate::protocol::{ExpiredMessage, ResolvedMessage, ServerInfoMessage};

/// Events sent from async tasks to the winit event loop.
pub enum AppEvent {
    /// Notification received from server or local HTTP endpoint.
    IncomingNotification {
        /// Stable origin identity used for deduplication and action routing.
        server_key: String,
        server_label: String,
        payload: NotificationPayload,
    },

    /// Connection status changed for a server.
    /// `error` is `Some` when a disconnect was caused by a failure
    /// (e.g. auth rejection, DNS lookup failure, connection refused) —
    /// the UI surfaces it so the user knows *why* it won't connect.
    /// On successful connect, `error` is always `None`.
    ConnectionStatus {
        server_url: String,
        connected: bool,
        error: Option<String>,
    },

    /// Server advertised its capabilities right after WS handshake.
    /// Stored against the connection so the settings UI can show what
    /// the server is doing on its end (e.g. pushing calendar reminders).
    ServerInfoReceived {
        server_url: String,
        info: ServerInfoMessage,
    },

    /// Exclusive notification was resolved by another client.
    NotificationResolved {
        server_key: String,
        resolved: ResolvedMessage,
    },

    /// Exclusive notification's maxWait elapsed without resolution.
    /// TODO: keep card visible with a disabled "Timed out" pill instead
    /// of dismissing — see TODO.md.
    NotificationExpired {
        server_key: String,
        expired: ExpiredMessage,
    },

    /// Icon fetched asynchronously (from URL), ready for GPU upload.
    IconLoaded {
        notification_id: i64,
        image: image::RgbaImage,
    },

    /// Toggle the notification center window.
    ToggleCenter,

    /// Notification store changed externally (e.g. via HTTP endpoint).
    CenterDirty,

    /// Result of a locally-executed popup action (non-exclusive, or exclusive
    /// with no connected server). `success` dismisses the toast; failure marks
    /// the action errored so the button reflects it.
    PopupActionResult {
        queue_id: i64,
        action_idx: usize,
        success: bool,
    },

    /// Request to open the settings window.
    OpenSettings,

    /// Config file changed on disk — reload it.
    ConfigChanged,

    /// Settings window's Test button: check that `url` accepts `secret`
    /// (the values currently in the form, saved or not) with a one-off
    /// handshake. The running clients are not touched.
    TestServer { url: String, secret: String },

    /// Outcome of a [`AppEvent::TestServer`] check, for exactly these values.
    ServerTestResult {
        url: String,
        secret: String,
        outcome: Result<(), String>,
    },

    /// Tray: Do Not Disturb submenu, or the center footer's switch.
    SetDnd(DndChoice),

    /// Tray: Clear All Notifications.
    ClearAll,

    /// Tray: reconnect the server with this URL now.
    ReconnectServer(String),

    /// Tray: reconnect every server now.
    ReconnectAll,

    /// Tray: flip Start at Login.
    ToggleAutostart,

    /// The calendar's next upcoming event changed (`None`: nothing ahead).
    NextEvent(Option<UpcomingEvent>),

    /// Request to quit the application.
    Quit,
}

/// The next event the calendar will remind about, for the tray's "Next:" line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpcomingEvent {
    pub summary: String,
    pub start: DateTime<Utc>,
}

impl std::fmt::Debug for AppEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncomingNotification {
                server_key,
                server_label,
                ..
            } => {
                write!(f, "IncomingNotification({server_label}, {server_key})")
            }
            Self::ConnectionStatus {
                server_url,
                connected,
                error,
            } => {
                write!(
                    f,
                    "ConnectionStatus({}, {}{})",
                    server_url,
                    connected,
                    error
                        .as_deref()
                        .map(|e| format!(", err={}", e))
                        .unwrap_or_default()
                )
            }
            Self::ServerInfoReceived { server_url, info } => {
                write!(
                    f,
                    "ServerInfoReceived({}, calendars={})",
                    server_url,
                    info.calendars.len()
                )
            }
            Self::NotificationResolved {
                server_key,
                resolved,
            } => {
                write!(
                    f,
                    "NotificationResolved({}, {})",
                    resolved.notification_id, server_key
                )
            }
            Self::NotificationExpired {
                server_key,
                expired,
            } => {
                write!(
                    f,
                    "NotificationExpired({}, {})",
                    expired.notification_id, server_key
                )
            }
            Self::IconLoaded {
                notification_id, ..
            } => {
                write!(f, "IconLoaded({})", notification_id)
            }
            Self::ToggleCenter => write!(f, "ToggleCenter"),
            Self::CenterDirty => write!(f, "CenterDirty"),
            Self::PopupActionResult {
                queue_id,
                action_idx,
                success,
            } => write!(
                f,
                "PopupActionResult(id={}, action={}, success={})",
                queue_id, action_idx, success
            ),
            Self::OpenSettings => write!(f, "OpenSettings"),
            Self::ConfigChanged => write!(f, "ConfigChanged"),
            // Never print the secret.
            Self::TestServer { url, .. } => write!(f, "TestServer({url})"),
            Self::ServerTestResult { url, outcome, .. } => {
                write!(f, "ServerTestResult({url}, {outcome:?})")
            }
            Self::SetDnd(choice) => write!(f, "SetDnd({choice:?})"),
            Self::ClearAll => write!(f, "ClearAll"),
            Self::ReconnectServer(url) => write!(f, "ReconnectServer({url})"),
            Self::ReconnectAll => write!(f, "ReconnectAll"),
            Self::ToggleAutostart => write!(f, "ToggleAutostart"),
            Self::NextEvent(event) => write!(f, "NextEvent({:?})", event.as_ref().map(|e| e.start)),
            Self::Quit => write!(f, "Quit"),
        }
    }
}
