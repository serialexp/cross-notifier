// Persistent notification store for the notification center.
// Stores notifications as JSON, same format/location as the Go daemon.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::notification::NotificationPayload;

pub type SharedStore = Arc<std::sync::RwLock<NotificationStore>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredNotification {
    pub id: i64,
    pub payload: NotificationPayload,
    /// Stable origin identity. Empty for records written before this field existed.
    #[serde(default)]
    pub server_key: String,
    pub server_label: String,
    /// True while the source says this stable notification remains active.
    #[serde(default)]
    pub ongoing: bool,
    /// Last time this ongoing condition was allowed to interrupt the user.
    /// Missing on legacy records; those fall back to `created_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_notified_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// True once the server reported that this notification's response window
    /// (`maxWait`) closed. Its actions can no longer be taken, so the center
    /// shows a disabled "Timed out" pill in place of the buttons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,

    /// Indices of actions whose last invocation failed. Transient UI state so
    /// the center can render the failure; never persisted (a stale "errored"
    /// button across restarts would be meaningless).
    #[serde(skip)]
    pub errored_actions: HashSet<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OngoingUpsert {
    pub id: i64,
    pub should_notify: bool,
}

#[derive(Serialize, Deserialize)]
struct StoreFile {
    notifications: Vec<StoredNotification>,
}

pub struct NotificationStore {
    notifications: Vec<StoredNotification>,
    path: PathBuf,
    next_id: i64,
}

impl NotificationStore {
    /// Load store from disk, or create empty if file doesn't exist.
    pub fn load(path: PathBuf) -> Self {
        let notifications = match std::fs::read_to_string(&path) {
            Ok(data) => match serde_json::from_str::<StoreFile>(&data) {
                Ok(file) => {
                    info!("Loaded {} stored notifications", file.notifications.len());
                    file.notifications
                }
                Err(e) => {
                    warn!("Failed to parse notification store: {}", e);
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };

        let next_id = notifications.iter().map(|n| n.id).max().unwrap_or(0) + 1;

        Self {
            notifications,
            path,
            next_id,
        }
    }

    /// Default store path (same location as Go daemon).
    pub fn default_path() -> PathBuf {
        let config_dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        config_dir.join("cross-notifier").join("notifications.json")
    }

    fn save(&self) {
        let file = StoreFile {
            notifications: self.notifications.clone(),
        };
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(&file) {
            Ok(data) => {
                if let Err(e) = std::fs::write(&self.path, data) {
                    warn!("Failed to save notification store: {}", e);
                }
            }
            Err(e) => warn!("Failed to serialize notification store: {}", e),
        }
    }

    /// Test/legacy convenience for adding a notification without origin data.
    #[cfg(test)]
    pub fn add(&mut self, payload: NotificationPayload, server_label: String) -> i64 {
        self.add_from_origin(payload, String::new(), server_label, Utc::now())
    }

    /// Add a historical notification while preserving its stable origin for
    /// scoped action routing and resolution. `arrived_at` is when it reached
    /// this machine, which a toast that expires into the center keeps.
    pub fn add_from_origin(
        &mut self,
        payload: NotificationPayload,
        server_key: String,
        server_label: String,
        arrived_at: DateTime<Utc>,
    ) -> i64 {
        self.push_historical(payload, server_key, server_label, arrived_at, false)
    }

    /// Add a notification whose response window the server closed before the
    /// user acted on it. It is kept for reference with its actions disabled.
    pub fn add_timed_out(
        &mut self,
        payload: NotificationPayload,
        server_key: String,
        server_label: String,
    ) -> i64 {
        self.push_historical(payload, server_key, server_label, Utc::now(), true)
    }

    fn push_historical(
        &mut self,
        payload: NotificationPayload,
        server_key: String,
        server_label: String,
        created_at: DateTime<Utc>,
        timed_out: bool,
    ) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.notifications.push(StoredNotification {
            id,
            payload,
            server_key,
            server_label,
            ongoing: false,
            last_notified_at: None,
            created_at,
            timed_out,
            errored_actions: HashSet::new(),
        });
        self.save();
        id
    }

    /// Mark every record with this origin-scoped server ID as timed out.
    /// Returns true if any record was found (already timed out or not).
    pub fn mark_timed_out(&mut self, server_key: &str, server_id: &str) -> bool {
        if server_id.is_empty() {
            return false;
        }
        let mut found = false;
        let mut changed = false;
        for n in self
            .notifications
            .iter_mut()
            .filter(|n| n.server_key == server_key && n.payload.id == server_id)
        {
            found = true;
            changed |= !n.timed_out;
            n.timed_out = true;
        }
        if changed {
            self.save();
        }
        found
    }

    /// Set/clear the transient "this action failed" flag for a stored
    /// notification by store ID. Not persisted.
    pub fn set_action_errored(&mut self, id: i64, action_idx: usize, errored: bool) {
        if let Some(n) = self.notifications.iter_mut().find(|n| n.id == id) {
            if errored {
                n.errored_actions.insert(action_idx);
            } else {
                n.errored_actions.remove(&action_idx);
            }
        }
    }

    /// Flag an action as failed by origin-scoped server ID + label. Not persisted.
    pub fn mark_action_error(
        &mut self,
        server_key: &str,
        server_id: &str,
        action_label: &str,
    ) -> bool {
        if server_id.is_empty() {
            return false;
        }
        if let Some(n) = self
            .notifications
            .iter_mut()
            .find(|n| n.server_key == server_key && n.payload.id == server_id)
            && let Some(idx) = n
                .payload
                .actions
                .iter()
                .position(|a| a.label == action_label)
        {
            n.errored_actions.insert(idx);
            return true;
        }
        false
    }

    /// Insert or refresh an ongoing stable notification. Existing records keep
    /// their local ID and original creation time so repeats do not reorder history.
    pub fn upsert_ongoing(
        &mut self,
        payload: NotificationPayload,
        server_key: String,
        server_label: String,
        now: DateTime<Utc>,
        renotify_after: chrono::Duration,
        mark_notified: bool,
    ) -> OngoingUpsert {
        if !payload.id.is_empty()
            && let Some(existing) = self
                .notifications
                .iter_mut()
                .find(|n| n.ongoing && n.server_key == server_key && n.payload.id == payload.id)
        {
            existing.payload = payload;
            existing.server_label = server_label;
            let last_notified_at = existing.last_notified_at.unwrap_or(existing.created_at);
            let should_notify = now.signed_duration_since(last_notified_at) >= renotify_after;
            if should_notify && mark_notified {
                existing.last_notified_at = Some(now);
            }
            let id = existing.id;
            self.save();
            return OngoingUpsert { id, should_notify };
        }

        let id = self.next_id;
        self.next_id += 1;
        self.notifications.push(StoredNotification {
            id,
            payload,
            server_key,
            server_label,
            ongoing: true,
            last_notified_at: mark_notified.then_some(now),
            created_at: now,
            timed_out: false,
            errored_actions: HashSet::new(),
        });
        self.save();
        OngoingUpsert {
            id,
            should_notify: true,
        }
    }

    /// Remove a notification by ID. Returns true if found.
    pub fn remove(&mut self, id: i64) -> bool {
        if let Some(pos) = self.notifications.iter().position(|n| n.id == id) {
            self.notifications.remove(pos);
            self.save();
            true
        } else {
            false
        }
    }

    /// Remove every listed notification (a repeated notification's arrivals)
    /// at once. Returns how many were found.
    pub fn remove_many(&mut self, ids: &[i64]) -> usize {
        let before = self.notifications.len();
        self.notifications.retain(|n| !ids.contains(&n.id));
        let removed = before - self.notifications.len();
        if removed > 0 {
            self.save();
        }
        removed
    }

    /// Remove all records matching a stable origin-scoped notification ID.
    pub fn remove_by_key(&mut self, server_key: &str, server_id: &str) -> bool {
        let before = self.notifications.len();
        self.notifications
            .retain(|n| !(n.server_key == server_key && n.payload.id == server_id));
        let changed = self.notifications.len() != before;
        if changed {
            self.save();
        }
        changed
    }

    /// Clear all notifications.
    pub fn clear(&mut self) {
        self.notifications.clear();
        self.save();
    }

    pub fn list(&self) -> &[StoredNotification] {
        &self.notifications
    }

    pub fn count(&self) -> usize {
        self.notifications.len()
    }

    pub fn ongoing_count(&self) -> usize {
        self.notifications.iter().filter(|n| n.ongoing).count()
    }

    pub fn has_ongoing(&self, server_key: &str, server_id: &str) -> bool {
        !server_id.is_empty()
            && self
                .notifications
                .iter()
                .any(|n| n.ongoing && n.server_key == server_key && n.payload.id == server_id)
    }

    pub fn get(&self, id: i64) -> Option<&StoredNotification> {
        self.notifications.iter().find(|n| n.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_payload(title: &str, message: &str) -> NotificationPayload {
        NotificationPayload {
            id: String::new(),
            source: String::new(),
            title: title.to_string(),
            message: message.to_string(),
            status: "info".to_string(),
            icon_data: String::new(),
            icon_href: String::new(),
            icon_path: String::new(),
            icon_id: String::new(),
            duration: 0,
            actions: Vec::new(),
            exclusive: false,
            store_on_expire: false,
            lifecycle: None,
        }
    }

    fn make_test_store(dir: &std::path::Path) -> NotificationStore {
        NotificationStore::load(dir.join("notifications.json"))
    }

    #[test]
    fn test_add_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());

        let id1 = store.add(make_test_payload("Title 1", "Msg 1"), "server".into());
        let id2 = store.add(make_test_payload("Title 2", "Msg 2"), "server".into());

        assert_eq!(store.count(), 2);
        assert_eq!(store.list()[0].id, id1);
        assert_eq!(store.list()[1].id, id2);
        assert_eq!(store.list()[0].payload.title, "Title 1");
        assert_eq!(store.list()[1].payload.title, "Title 2");
    }

    #[test]
    fn test_remove() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());

        let id1 = store.add(make_test_payload("A", "a"), "s".into());
        let id2 = store.add(make_test_payload("B", "b"), "s".into());
        let id3 = store.add(make_test_payload("C", "c"), "s".into());

        assert!(store.remove(id2));
        assert_eq!(store.count(), 2);
        assert_eq!(store.list()[0].id, id1);
        assert_eq!(store.list()[1].id, id3);
    }

    #[test]
    fn remove_many_takes_out_every_listed_arrival_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());
        let a = store.add(make_test_payload("Renewed", "1"), "s".into());
        let b = store.add(make_test_payload("Other", "2"), "s".into());
        let c = store.add(make_test_payload("Renewed", "3"), "s".into());

        assert_eq!(store.remove_many(&[a, c, 999]), 2);
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].id, b);
        assert_eq!(make_test_store(dir.path()).count(), 1);
        assert_eq!(store.remove_many(&[a]), 0);
    }

    #[test]
    fn an_added_notification_keeps_its_arrival_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());
        let arrived = Utc::now() - chrono::Duration::minutes(5);
        let id = store.add_from_origin(
            make_test_payload("Renewed", ""),
            "s".into(),
            "S".into(),
            arrived,
        );
        assert_eq!(store.get(id).unwrap().created_at, arrived);
    }

    #[test]
    fn test_remove_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());
        store.add(make_test_payload("A", "a"), "s".into());

        assert!(!store.remove(999));
        assert_eq!(store.count(), 1);
    }

    #[test]
    fn test_clear() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());

        store.add(make_test_payload("A", "a"), "s".into());
        store.add(make_test_payload("B", "b"), "s".into());
        store.add(make_test_payload("C", "c"), "s".into());

        store.clear();
        assert_eq!(store.count(), 0);
        assert!(store.list().is_empty());
    }

    #[test]
    fn test_persistence_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");

        {
            let mut store = NotificationStore::load(path.clone());
            store.add(make_test_payload("Title 1", "Msg 1"), "server-a".into());
            store.add(make_test_payload("Title 2", "Msg 2"), "server-b".into());
        }

        // Reload from disk
        let store = NotificationStore::load(path);
        assert_eq!(store.count(), 2);
        assert_eq!(store.list()[0].payload.title, "Title 1");
        assert_eq!(store.list()[0].server_label, "server-a");
        assert_eq!(store.list()[1].payload.title, "Title 2");
        assert_eq!(store.list()[1].server_label, "server-b");
    }

    #[test]
    fn test_load_nonexistent_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = NotificationStore::load(dir.path().join("does-not-exist.json"));
        assert_eq!(store.count(), 0);
    }

    #[test]
    fn test_next_id_after_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");

        {
            let mut store = NotificationStore::load(path.clone());
            store.add(make_test_payload("A", "a"), "s".into()); // id 1
            store.add(make_test_payload("B", "b"), "s".into()); // id 2
            store.remove(1); // remove first, max id is still 2
        }

        let mut store = NotificationStore::load(path);
        let new_id = store.add(make_test_payload("C", "c"), "s".into());
        assert_eq!(new_id, 3); // next after max(2) = 3
    }

    #[test]
    fn test_get_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());

        let id1 = store.add(make_test_payload("First", "msg1"), "s".into());
        let _id2 = store.add(make_test_payload("Second", "msg2"), "s".into());

        let found = store.get(id1).unwrap();
        assert_eq!(found.payload.title, "First");
        assert_eq!(found.payload.message, "msg1");

        assert!(store.get(999).is_none());
    }

    #[test]
    fn ongoing_upsert_is_origin_scoped_and_persistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        let mut first = make_test_payload("First", "a");
        first.id = "am-1".to_string();
        let mut store = NotificationStore::load(path.clone());
        let now = Utc::now();
        let inserted = store.upsert_ongoing(
            first,
            "https://one".into(),
            "One".into(),
            now,
            chrono::Duration::minutes(30),
            true,
        );
        assert!(inserted.should_notify);
        let id = inserted.id;
        let created_at = store.get(id).unwrap().created_at;

        let mut updated = make_test_payload("Updated", "b");
        updated.id = "am-1".to_string();
        let refreshed = store.upsert_ongoing(
            updated,
            "https://one".into(),
            "Renamed".into(),
            now + chrono::Duration::minutes(29),
            chrono::Duration::minutes(30),
            true,
        );
        assert_eq!(refreshed.id, id);
        assert!(!refreshed.should_notify);
        assert_eq!(store.count(), 1);
        assert_eq!(store.ongoing_count(), 1);
        assert_eq!(store.get(id).unwrap().created_at, created_at);
        assert_eq!(store.get(id).unwrap().payload.title, "Updated");

        let loaded = NotificationStore::load(path);
        assert_eq!(loaded.ongoing_count(), 1);
        assert_eq!(loaded.get(id).unwrap().server_key, "https://one");
    }

    #[test]
    fn ongoing_renotifies_at_threshold_and_persists_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        let now = Utc::now();
        let mut payload = make_test_payload("First", "a");
        payload.id = "am-1".to_string();
        let mut store = NotificationStore::load(path.clone());
        store.upsert_ongoing(
            payload.clone(),
            "https://one".into(),
            "One".into(),
            now,
            chrono::Duration::minutes(30),
            true,
        );
        assert!(
            !store
                .upsert_ongoing(
                    payload.clone(),
                    "https://one".into(),
                    "One".into(),
                    now + chrono::Duration::minutes(29),
                    chrono::Duration::minutes(30),
                    true,
                )
                .should_notify
        );
        assert!(
            store
                .upsert_ongoing(
                    payload.clone(),
                    "https://one".into(),
                    "One".into(),
                    now + chrono::Duration::minutes(30),
                    chrono::Duration::minutes(30),
                    true,
                )
                .should_notify
        );

        let mut reloaded = NotificationStore::load(path);
        assert!(
            !reloaded
                .upsert_ongoing(
                    payload,
                    "https://one".into(),
                    "One".into(),
                    now + chrono::Duration::minutes(31),
                    chrono::Duration::minutes(30),
                    true,
                )
                .should_notify
        );
    }

    #[test]
    fn ongoing_due_check_can_defer_marking_until_popup_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let mut payload = make_test_payload("First", "a");
        payload.id = "am-1".to_string();
        let mut store = make_test_store(dir.path());
        store.upsert_ongoing(
            payload.clone(),
            "https://one".into(),
            "One".into(),
            now,
            chrono::Duration::minutes(30),
            true,
        );
        let due = now + chrono::Duration::minutes(30);
        assert!(
            store
                .upsert_ongoing(
                    payload.clone(),
                    "https://one".into(),
                    "One".into(),
                    due,
                    chrono::Duration::minutes(30),
                    false,
                )
                .should_notify
        );
        assert!(
            store
                .upsert_ongoing(
                    payload,
                    "https://one".into(),
                    "One".into(),
                    due,
                    chrono::Duration::minutes(30),
                    true,
                )
                .should_notify
        );
    }

    #[test]
    fn ongoing_remove_is_scoped_by_server_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = make_test_store(dir.path());
        for key in ["https://one", "https://two"] {
            let mut payload = make_test_payload(key, "message");
            payload.id = "am-1".to_string();
            store.upsert_ongoing(
                payload,
                key.into(),
                key.into(),
                Utc::now(),
                chrono::Duration::minutes(30),
                true,
            );
        }
        assert!(store.remove_by_key("https://one", "am-1"));
        assert_eq!(store.count(), 1);
        assert_eq!(store.list()[0].server_key, "https://two");
        assert!(!store.remove_by_key("https://one", "am-1"));
    }

    #[test]
    fn timed_out_records_persist_and_are_origin_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        let mut payload = make_test_payload("Approve?", "deploy");
        payload.id = "n-1".to_string();
        {
            let mut store = NotificationStore::load(path.clone());
            let id = store.add_timed_out(payload.clone(), "https://one".into(), "One".into());
            assert!(store.get(id).unwrap().timed_out);
            store.add_from_origin(
                payload.clone(),
                "https://two".into(),
                "Two".into(),
                Utc::now(),
            );
        }
        let mut store = NotificationStore::load(path.clone());
        assert!(store.list()[0].timed_out);
        assert!(!store.list()[1].timed_out);

        assert!(store.mark_timed_out("https://two", "n-1"));
        assert!(!store.mark_timed_out("https://three", "n-1"));
        assert!(!store.mark_timed_out("https://two", ""));
        let store = NotificationStore::load(path);
        assert!(store.list().iter().all(|n| n.timed_out));
    }

    #[test]
    fn legacy_records_without_ongoing_fields_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        std::fs::write(
            &path,
            r#"{"notifications":[{"id":1,"payload":{"title":"Old"},"serverLabel":"old","createdAt":"2026-01-01T00:00:00Z"}]}"#,
        )
        .unwrap();
        let store = NotificationStore::load(path);
        assert_eq!(store.count(), 1);
        assert_eq!(store.ongoing_count(), 0);
        assert!(store.list()[0].server_key.is_empty());
        assert!(!store.list()[0].timed_out);
    }
}
