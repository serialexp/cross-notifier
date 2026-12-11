// Notification data model matching the Go daemon's JSON protocol.
// Handles notification lifecycle: creation, expiry, dismissal.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Whether the icon sits on a light plate, decided when it loaded.
    pub icon_backing: crate::icon::IconBacking,

    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,

    /// UI state: expanded to show full message.
    pub expanded: bool,

    /// Action button states.
    pub action_states: Vec<ActionState>,

    /// Earlier arrivals of this same notification (see `repeats`), oldest
    /// first, folded into this toast while it was on screen.
    pub earlier: Vec<Arrival>,

    /// Set when another client resolved this exclusive notification: the
    /// toast shows who took which action instead of its keys, then leaves
    /// after [`RESOLVED_LINGER`] without going to the center.
    pub resolved: Option<Resolution>,
}

/// How long a toast another client resolved stays on screen (the design's
/// 2.5 s), so the user sees who handled it.
pub const RESOLVED_LINGER: std::time::Duration = std::time::Duration::from_millis(2500);

/// Who resolved an exclusive notification, and with which action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The resolving client's name (`X-Client-Name`); empty when it sent none.
    pub by: String,
    /// The label of the action it took.
    pub action: String,
}

/// One arrival of a repeated notification.
#[derive(Debug, Clone)]
pub struct Arrival {
    pub payload: NotificationPayload,
    pub created_at: DateTime<Utc>,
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
            icon_backing: crate::icon::IconBacking::Bare,
            created_at: now,
            expires_at,
            expanded: false,
            action_states: vec![ActionState::Idle; action_count],
            earlier: Vec::new(),
            resolved: None,
        }
    }

    /// How many times this notification arrived while its toast showed.
    pub fn repeat_count(&self) -> usize {
        self.earlier.len() + 1
    }

    /// The earlier arrivals an action on this toast leaves undone: those
    /// whose actions differ from the newest arrival's.
    pub fn undone_by_action(&self) -> impl Iterator<Item = &Arrival> {
        self.earlier
            .iter()
            .filter(|a| a.payload.actions != self.payload.actions)
    }

    /// Every arrival folded into this toast, oldest first, this one last.
    pub fn arrivals(&self) -> impl Iterator<Item = (&NotificationPayload, DateTime<Utc>)> {
        self.earlier
            .iter()
            .map(|a| (&a.payload, a.created_at))
            .chain(std::iter::once((&self.payload, self.created_at)))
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

    /// The local ID of the toast on screen that `payload` repeats and can
    /// take in, if any. A notification with a stable id never repeats. A
    /// toast with an action still running isn't bumped (its result would
    /// land on the new arrival), nor is one whose repeat differs in icon
    /// (the toast keeps the icon it has) or in being stored on expiry (all
    /// arrivals expire together).
    pub fn find_repeat(&self, server_key: &str, payload: &NotificationPayload) -> Option<i64> {
        let key = crate::repeats::repeat_key(server_key, payload)?;
        self.notifications
            .iter()
            .find(|n| {
                crate::repeats::repeat_key(&n.server_key, &n.payload).as_ref() == Some(&key)
                    && !n.action_states.contains(&ActionState::Loading)
                    && n.payload.store_on_expire == payload.store_on_expire
                    && n.payload.icon_data == payload.icon_data
                    && n.payload.icon_href == payload.icon_href
                    && n.payload.icon_path == payload.icon_path
            })
            .map(|n| n.id)
    }

    /// Fold a repeat into toast `id` (from [`Self::find_repeat`]): it counts
    /// one more arrival, shows the newest message and runs its full time
    /// again. Returns whether the toast was still there.
    pub fn bump_repeat(
        &mut self,
        id: i64,
        server_label: String,
        payload: NotificationPayload,
    ) -> bool {
        let Some(toast) = self.get_mut(id) else {
            return false;
        };
        let now = Utc::now();
        let previous = std::mem::replace(&mut toast.payload, payload);
        toast.earlier.push(Arrival {
            payload: previous,
            created_at: toast.created_at,
        });
        toast.created_at = now;
        toast.expires_at = expires_at_for(&toast.payload, now);
        toast.action_states = vec![ActionState::Idle; toast.payload.actions.len()];
        toast.server_label = server_label;
        true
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

    #[cfg(test)]
    fn visible_mut_for_test(&mut self) -> &mut [Notification] {
        &mut self.notifications
    }

    pub fn get(&self, id: i64) -> Option<&Notification> {
        self.notifications.iter().find(|n| n.id == id)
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

    /// Mark the toast for `server_id` as resolved by another client: it
    /// shows `resolution` and leaves after [`RESOLVED_LINGER`]. A toast with
    /// its own action running is left alone, since the resolution is this
    /// client's and the caller removes the toast as usual. Returns whether a
    /// toast was marked.
    pub fn mark_resolved(
        &mut self,
        server_key: &str,
        server_id: &str,
        resolution: Resolution,
    ) -> bool {
        if server_id.is_empty() {
            return false;
        }
        let Some(toast) = self
            .notifications
            .iter_mut()
            .find(|n| n.server_key == server_key && n.server_id == server_id)
        else {
            return false;
        };
        if toast.action_states.contains(&ActionState::Loading) {
            return false;
        }
        let linger = chrono::Duration::from_std(RESOLVED_LINGER).expect("linger fits");
        toast.expires_at = Some(Utc::now() + linger);
        toast.resolved = Some(resolution);
        true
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

    fn resolution() -> Resolution {
        Resolution {
            by: "laptop".into(),
            action: "Approve".into(),
        }
    }

    fn exclusive(id: &str) -> NotificationPayload {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": "Deploy to production",
            "exclusive": true,
            "duration": 0,
            "actions": [{"label": "Approve", "url": "https://deploy/approve"}]
        }))
        .unwrap()
    }

    #[test]
    fn a_toast_resolved_elsewhere_shows_who_and_leaves_shortly() {
        let mut queue = NotificationQueue::new();
        queue.add("s".into(), "S".into(), exclusive("d-1"));
        assert_eq!(queue.visible()[0].expires_at, None);

        let before = Utc::now();
        assert!(queue.mark_resolved("s", "d-1", resolution()));
        let toast = &queue.visible()[0];
        assert_eq!(toast.resolved, Some(resolution()));
        let linger = chrono::Duration::from_std(RESOLVED_LINGER).unwrap();
        let expires = toast.expires_at.expect("a resolved toast expires");
        assert!(expires >= before + linger && expires <= Utc::now() + linger);
    }

    #[test]
    fn a_toast_running_its_own_action_is_not_marked_resolved_elsewhere() {
        let mut queue = NotificationQueue::new();
        queue.add("s".into(), "S".into(), exclusive("d-1"));
        queue.visible_mut_for_test()[0].action_states[0] = ActionState::Loading;
        assert!(!queue.mark_resolved("s", "d-1", resolution()));
        assert_eq!(queue.visible()[0].resolved, None);
    }

    #[test]
    fn only_the_resolved_servers_toast_is_marked() {
        let mut queue = NotificationQueue::new();
        queue.add("s".into(), "S".into(), exclusive("d-1"));
        assert!(!queue.mark_resolved("other", "d-1", resolution()));
        assert!(!queue.mark_resolved("s", "d-2", resolution()));
        assert!(!queue.mark_resolved("s", "", resolution()));
        assert_eq!(queue.visible()[0].resolved, None);
    }

    fn repeat(source: &str, title: &str, message: &str) -> NotificationPayload {
        serde_json::from_value(serde_json::json!({
            "source": source,
            "title": title,
            "message": message,
            "duration": 60
        }))
        .unwrap()
    }

    #[test]
    fn a_repeat_bumps_the_toast_on_screen_instead_of_stacking() {
        let mut queue = NotificationQueue::new();
        let id = queue.add("s".into(), "S".into(), repeat("aws", "Renewed", "first"));
        let first_at = queue.visible()[0].created_at;
        queue.visible_mut_for_test()[0].expires_at = Some(Utc::now());

        let second = repeat("aws", "Renewed", "second");
        assert_eq!(queue.find_repeat("s", &second), Some(id));
        assert!(queue.bump_repeat(id, "S".into(), second));
        assert_eq!(queue.len(), 1);
        let toast = &queue.visible()[0];
        assert_eq!(toast.repeat_count(), 2);
        assert_eq!(toast.message(), "second");
        assert!(toast.expires_at.unwrap() > Utc::now() + chrono::Duration::seconds(50));
        let arrivals: Vec<_> = toast
            .arrivals()
            .map(|(p, at)| (p.message.clone(), at))
            .collect();
        assert_eq!(arrivals[0], ("first".to_string(), first_at));
        assert_eq!(arrivals[1].0, "second");
    }

    #[test]
    fn only_the_same_notification_bumps_a_toast() {
        let mut queue = NotificationQueue::new();
        queue.add("s".into(), "S".into(), repeat("aws", "Renewed", ""));
        for (server, payload) in [
            ("other", repeat("aws", "Renewed", "")),
            ("s", repeat("gcp", "Renewed", "")),
            ("s", repeat("aws", "Expired", "")),
            ("s", payload("x-1", "Renewed")),
        ] {
            assert_eq!(queue.find_repeat(server, &payload), None);
        }
        assert_eq!(queue.visible()[0].repeat_count(), 1);
    }

    #[test]
    fn an_action_leaves_undone_only_arrivals_with_other_actions() {
        let mut queue = NotificationQueue::new();
        let id = queue.add("s".into(), "S".into(), repeat("aws", "Renewed", "first"));
        let mut other = repeat("aws", "Renewed", "second");
        other.actions = vec![Action {
            label: "Renew".into(),
            url: "https://example.test/renew?profile=dev".into(),
            method: String::new(),
            headers: Default::default(),
            body: String::new(),
            open: false,
        }];
        queue.bump_repeat(id, "S".into(), other.clone());
        queue.bump_repeat(id, "S".into(), other);
        let toast = &queue.visible()[0];
        let undone: Vec<_> = toast
            .undone_by_action()
            .map(|a| a.payload.message.as_str())
            .collect();
        assert_eq!(undone, ["first"]);
    }

    #[test]
    fn a_toast_takes_in_a_repeat_only_when_it_would_look_and_expire_the_same() {
        let mut queue = NotificationQueue::new();
        let id = queue.add("s".into(), "S".into(), repeat("aws", "Renewed", ""));
        let mut other_icon = repeat("aws", "Renewed", "");
        other_icon.icon_href = "https://example.test/icon.png".to_string();
        let mut not_stored = repeat("aws", "Renewed", "");
        not_stored.store_on_expire = !not_stored.store_on_expire;
        for payload in [other_icon, not_stored] {
            assert_eq!(queue.find_repeat("s", &payload), None);
        }

        let same = repeat("aws", "Renewed", "");
        assert_eq!(queue.find_repeat("s", &same), Some(id));
        // Not while one of its actions is still running.
        queue.visible_mut_for_test()[0].action_states = vec![ActionState::Loading];
        assert_eq!(queue.find_repeat("s", &same), None);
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
