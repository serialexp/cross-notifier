// Notification data model matching the Go daemon's JSON protocol.
// Handles notification lifecycle: creation, expiry, dismissal.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    pub label: String,

    #[serde(default)]
    pub url: String,

    #[serde(default)]
    pub method: String,

    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,

    #[serde(default)]
    pub body: String,

    #[serde(default)]
    pub open: bool,
}

/// Notification as received from the server or local HTTP endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPayload {
    #[serde(default)]
    pub id: String,

    #[serde(default)]
    pub source: String,

    #[serde(default)]
    pub title: String,

    #[serde(default)]
    pub message: String,

    /// One of: info, success, warning, error
    #[serde(default)]
    pub status: String,

    /// Base64-encoded image data (highest priority icon source).
    #[serde(default)]
    pub icon_data: String,

    /// URL to fetch icon from (medium priority).
    #[serde(default)]
    pub icon_href: String,

    /// Local file path for icon (lowest priority, daemon-only).
    #[serde(default)]
    pub icon_path: String,

    /// Display duration in seconds. >0 = auto-close, <=0 = persistent.
    #[serde(default)]
    pub duration: i32,

    #[serde(default)]
    pub actions: Vec<Action>,

    /// If true, resolved when any client takes action.
    #[serde(default)]
    pub exclusive: bool,

    /// If true, persist to notification center after popup expires.
    /// Defaults to true — set to false to suppress center storage.
    #[serde(default = "default_true")]
    pub store_on_expire: bool,

    /// Source-defined lifecycle for stable ongoing notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<cross_notifier_core::NotificationLifecycle>,
}

/// Internal notification with local state for rendering and lifecycle.
#[allow(dead_code)]
pub struct Notification {
    /// Local sequential ID.
    pub id: i64,

    /// Server-assigned ID (for exclusive notifications).
    pub server_id: String,

    /// Stable identity of the server that sent this.
    pub server_key: String,

    /// Display label of the server that sent this.
    pub server_label: String,

    /// Original payload.
    pub payload: NotificationPayload,

    /// Decoded icon image. Present iff the notification has an icon; also the
    /// signal that an atlas image is registered under key `popup-{id}`.
    pub icon: Option<image::RgbaImage>,

    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,

    /// UI state: expanded to show full message.
    pub expanded: bool,

    /// Action button states.
    pub action_states: Vec<ActionState>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
pub enum ActionState {
    Idle,
    Loading,
    Success,
    Error,
    /// Drawn but not clickable (the "Timed out" pill on a stored card whose
    /// response window closed).
    Disabled,
}

fn expires_at_for(payload: &NotificationPayload, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (payload.duration > 0).then(|| now + chrono::Duration::seconds(payload.duration as i64))
}

impl Notification {
    pub fn from_payload(
        local_id: i64,
        server_key: String,
        server_label: String,
        payload: NotificationPayload,
    ) -> Self {
        let now = Utc::now();
        let expires_at = expires_at_for(&payload, now);
        let action_count = payload.actions.len();

        Self {
            id: local_id,
            server_id: payload.id.clone(),
            server_key,
            server_label,
            payload,
            icon: None,
            created_at: now,
            expires_at,
            expanded: false,
            action_states: vec![ActionState::Idle; action_count],
        }
    }

    pub fn is_expired(&self) -> bool {
        if self.expanded {
            return false; // expanded notifications don't auto-expire
        }
        match self.expires_at {
            Some(expires) => Utc::now() >= expires,
            None => false,
        }
    }

    pub fn title(&self) -> &str {
        &self.payload.title
    }

    pub fn message(&self) -> &str {
        &self.payload.message
    }

    pub fn status(&self) -> &str {
        &self.payload.status
    }

    pub fn source(&self) -> &str {
        &self.payload.source
    }
}

/// Manages the active notification queue.
pub struct NotificationQueue {
    notifications: Vec<Notification>,
    next_id: i64,
}

impl NotificationQueue {
    pub fn new() -> Self {
        Self {
            notifications: Vec::new(),
            next_id: 1,
        }
    }

    pub fn add(
        &mut self,
        server_key: String,
        server_label: String,
        payload: NotificationPayload,
    ) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let notification = Notification::from_payload(id, server_key, server_label, payload);
        self.notifications.push(notification);
        id
    }

    /// Refresh an existing stable notification without extending its original
    /// popup deadline. Returns its local ID when found.
    pub fn update_by_key(
        &mut self,
        server_key: &str,
        server_id: &str,
        server_label: String,
        payload: NotificationPayload,
    ) -> Option<i64> {
        if server_id.is_empty() {
            return None;
        }
        let notification = self
            .notifications
            .iter_mut()
            .find(|n| n.server_key == server_key && n.server_id == server_id)?;
        notification.server_label = server_label;
        notification.server_id = payload.id.clone();
        notification.action_states = vec![ActionState::Idle; payload.actions.len()];
        notification.payload = payload;
        Some(notification.id)
    }

    pub fn dismiss(&mut self, id: i64) -> Option<Notification> {
        if let Some(pos) = self.notifications.iter().position(|n| n.id == id) {
            Some(self.notifications.remove(pos))
        } else {
            None
        }
    }

    /// Remove expired notifications, returning them for potential center storage.
    pub fn prune_expired(&mut self) -> Vec<Notification> {
        let mut expired = Vec::new();
        let mut i = 0;
        while i < self.notifications.len() {
            if self.notifications[i].is_expired() {
                expired.push(self.notifications.remove(i));
            } else {
                i += 1;
            }
        }
        expired
    }

    /// Remove and return every notification, oldest first.
    pub fn drain(&mut self) -> Vec<Notification> {
        std::mem::take(&mut self.notifications)
    }

    pub fn visible(&self) -> &[Notification] {
        &self.notifications
    }

    /// Time until the soonest auto-expiry, or `None` if nothing will
    /// auto-expire (all notifications are persistent or currently
    /// expanded). Saturates at zero for already-due notifications.
    ///
    /// The event loop uses this to schedule a `WaitUntil` wake-up instead
    /// of polling every frame while a popup is on screen.
    pub fn next_expiry_in(&self) -> Option<std::time::Duration> {
        let now = Utc::now();
        self.notifications
            .iter()
            .filter(|n| !n.expanded) // expanded cards don't auto-expire
            .filter_map(|n| n.expires_at)
            .min()
            .map(|expiry| (expiry - now).to_std().unwrap_or(std::time::Duration::ZERO))
    }

    pub fn get_mut(&mut self, id: i64) -> Option<&mut Notification> {
        self.notifications.iter_mut().find(|n| n.id == id)
    }

    pub fn remove_by_key(&mut self, server_key: &str, server_id: &str) -> Option<Notification> {
        let pos = self
            .notifications
            .iter()
            .position(|n| n.server_key == server_key && n.server_id == server_id)?;
        Some(self.notifications.remove(pos))
    }

    pub fn len(&self) -> usize {
        self.notifications.len()
    }

    pub fn is_empty(&self) -> bool {
        self.notifications.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(id: &str, title: &str) -> NotificationPayload {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "duration": 60
        }))
        .unwrap()
    }

    #[test]
    fn stable_update_keeps_local_id_count_and_expiry() {
        let mut queue = NotificationQueue::new();
        let id = queue.add("https://one".into(), "One".into(), payload("am-1", "First"));
        let expiry = queue.visible()[0].expires_at;
        let updated = queue.update_by_key(
            "https://one",
            "am-1",
            "Renamed".into(),
            payload("am-1", "Updated"),
        );
        assert_eq!(updated, Some(id));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.visible()[0].title(), "Updated");
        assert_eq!(queue.visible()[0].expires_at, expiry);
    }

    #[test]
    fn stable_ids_are_scoped_by_server_key() {
        let mut queue = NotificationQueue::new();
        queue.add("https://one".into(), "One".into(), payload("am-1", "One"));
        queue.add("https://two".into(), "Two".into(), payload("am-1", "Two"));
        assert!(queue.remove_by_key("https://one", "am-1").is_some());
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.visible()[0].server_key, "https://two");
    }

    #[test]
    fn empty_ids_never_update_by_key() {
        let mut queue = NotificationQueue::new();
        queue.add("https://one".into(), "One".into(), payload("", "One"));
        assert_eq!(
            queue.update_by_key("https://one", "", "One".into(), payload("", "Two")),
            None
        );
        assert_eq!(queue.visible()[0].title(), "One");
    }
}
