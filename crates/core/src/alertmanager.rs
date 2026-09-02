//! Prometheus Alertmanager webhook → `Notification` translation.
//!
//! Alertmanager (`https://github.com/prometheus/alertmanager`) posts alert
//! groups to webhook receivers as v4-shaped JSON. This module accepts that
//! JSON directly so callers can wire Alertmanager at a cross-notifier
//! endpoint without an intermediate adapter. Each accepted webhook produces
//! exactly one `Notification` (one notification per alert *group*, not per
//! alert — grouping is configured on the Alertmanager side and represents
//! a single logical signal to the operator).
//!
//! Wire format reference:
//!   https://prometheus.io/docs/alerting/latest/configuration/#webhook_config
//!
//! Severity convention: we look at `commonLabels.severity` to map firing
//! alerts to cross-notifier statuses. Both `page` (gothab convention) and
//! `critical` (the Prometheus mixin convention) are recognised as
//! page-worthy. Anything else firing → `info`. Resolved → `success`,
//! regardless of severity.
//!
//! Dedup: the alertmanager `groupKey` is stable across re-fires of the
//! same alert group (every `repeat_interval`, default 4h). We hash it
//! into a short id so clients can recognise the re-fire and update their
//! existing notification rather than stack a fresh one. Hashing rather
//! than passing through directly because the raw groupKey contains `"`,
//! `{`, `}` etc. and is awkward as a notification identifier.
//!
//! Author note: the translation is intentionally lossy. The whole point
//! of cross-notifier is "is this important enough to look at my phone for"
//! — full alert payload context belongs in Alertmanager / Grafana, which
//! we link to via the action buttons.

use std::collections::{BTreeMap, HashMap};

use base64::Engine;
use chrono::{DateTime, Datelike, Utc};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::protocol::{Action, Notification, NotificationLifecycle};

/// One Alertmanager v4 webhook payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertmanagerWebhook {
    /// Wire format version. Currently `"4"`. We accept any value — older
    /// versions of Alertmanager have shipped `"3"` and the field is more
    /// useful for debugging than for branching.
    #[serde(default)]
    pub version: String,
    /// Stable per-alert-group key. Used as the dedup seed.
    #[serde(default)]
    pub group_key: String,
    /// `"firing"` or `"resolved"` — applies to the *group* as a whole.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub receiver: String,
    #[serde(default)]
    pub group_labels: HashMap<String, String>,
    /// Labels shared by every alert in this group. The `severity` label
    /// here is what we map to cross-notifier status.
    #[serde(default)]
    pub common_labels: HashMap<String, String>,
    /// Annotations shared by every alert in this group. The `summary`
    /// and `description` keys here, when present, are preferred over
    /// per-alert ones for building the notification title/message.
    #[serde(default)]
    pub common_annotations: HashMap<String, String>,
    /// Alertmanager's own URL (used as a fallback action button so the
    /// operator can silence or inspect from the alert).
    ///
    /// Note: the wire field is `externalURL` (all-caps "URL"), inherited
    /// from Go's standard `URL`-initialism JSON tag convention. The
    /// `rename_all = "camelCase"` above would produce `externalUrl`,
    /// which silently mismatches — so we override explicitly.
    #[serde(default, rename = "externalURL")]
    pub external_url: String,
    #[serde(default)]
    pub alerts: Vec<Alert>,
}

/// One individual alert within a group.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default)]
    pub annotations: HashMap<String, String>,
    /// RFC3339 — kept as a string because we don't actually need to parse
    /// it for the translation; passing it through avoids a chrono parse
    /// failure rejecting an otherwise-valid payload.
    #[serde(default)]
    pub starts_at: String,
    #[serde(default)]
    pub ends_at: String,
    /// Prometheus's URL for the originating query (the "graph" link).
    /// Used as the primary action button.
    ///
    /// Same casing quirk as `externalURL` — see the comment there.
    #[serde(default, rename = "generatorURL")]
    pub generator_url: String,
    #[serde(default)]
    pub fingerprint: String,
}

impl AlertmanagerWebhook {
    /// Lossy translation to a `Notification`. Returns `None` if the
    /// payload has nothing displayable (no summary, no alertname, no
    /// description) — that's the only "malformed" case worth rejecting.
    pub fn to_notification(&self) -> Option<Notification> {
        let title = self.derive_title()?;
        let lifecycle = self.notification_lifecycle();
        let message = self.derive_message(lifecycle);
        let status = self.cross_notifier_status(lifecycle);
        let actions = self.derive_actions();
        let id = self.derive_id();

        Some(Notification {
            id,
            source: "alertmanager".to_string(),
            title,
            message,
            status,
            lifecycle: Some(lifecycle),
            // A newly seen ongoing alert gets one brief desktop popup. The daemon
            // deduplicates repeats by stable ID and consumes resolved updates as
            // removal tombstones, so neither causes repeated desktop interruption.
            duration: if lifecycle == NotificationLifecycle::Ongoing {
                5
            } else {
                0
            },
            actions,
            // Alerts are useful to keep in notification-center history
            // even after they auto-dismiss from the popup.
            store_on_expire: true,
            ..Default::default()
        })
    }

    /// Prefer the group status, but tolerate webhook producers that omit it or
    /// send an unknown value by falling back to the per-alert statuses. A group
    /// remains ongoing while any constituent alert is firing.
    fn notification_lifecycle(&self) -> NotificationLifecycle {
        if self.status.eq_ignore_ascii_case("resolved") {
            return NotificationLifecycle::Resolved;
        }
        if self.status.eq_ignore_ascii_case("firing") {
            return NotificationLifecycle::Ongoing;
        }
        if !self.alerts.is_empty()
            && self
                .alerts
                .iter()
                .all(|alert| alert.status.eq_ignore_ascii_case("resolved"))
        {
            NotificationLifecycle::Resolved
        } else {
            NotificationLifecycle::Ongoing
        }
    }

    fn cross_notifier_status(&self, lifecycle: NotificationLifecycle) -> String {
        if lifecycle == NotificationLifecycle::Resolved {
            return "success".to_string();
        }
        match self
            .common_labels
            .get("severity")
            .map(|s| s.as_str())
            .unwrap_or("")
        {
            // `page` is the gothab convention from
            // docs/design/production-database.md. `critical` is the
            // Prometheus mixin convention. Treat both the same.
            "page" | "critical" => "error".to_string(),
            "warning" => "warning".to_string(),
            _ => "info".to_string(),
        }
    }

    fn derive_title(&self) -> Option<String> {
        // Preference order: common summary → first per-alert summary →
        // alertname. Anything else is a payload we can't title.
        if let Some(s) = non_empty(self.common_annotations.get("summary")) {
            return Some(s);
        }
        for alert in &self.alerts {
            if let Some(s) = non_empty(alert.annotations.get("summary")) {
                return Some(s);
            }
        }
        if let Some(name) = non_empty(self.common_labels.get("alertname")) {
            return Some(format!("Alert: {name}"));
        }
        // Last-ditch: just say something happened. Better an ugly
        // notification than a silent dropped page.
        if !self.alerts.is_empty() {
            return Some(format!("Alertmanager: {} alert(s)", self.alerts.len()));
        }
        None
    }

    fn derive_message(&self, lifecycle: NotificationLifecycle) -> String {
        let mut parts: Vec<String> = Vec::new();

        if lifecycle == NotificationLifecycle::Resolved {
            parts.push("Resolved.".to_string());
        }

        if let Some(desc) = non_empty(self.common_annotations.get("description")) {
            parts.push(desc);
        } else {
            // Fall back to per-alert descriptions. For groups with many
            // alerts this can get long; cap at three to keep the
            // notification scannable. The action buttons let the operator
            // open Alertmanager for the full list.
            for alert in self.alerts.iter().take(3) {
                if let Some(desc) = non_empty(alert.annotations.get("description")) {
                    parts.push(desc);
                } else if let Some(instance) = non_empty(alert.labels.get("instance")) {
                    parts.push(format!("on {instance}"));
                }
            }
        }

        if self.alerts.len() > 3 {
            parts.push(format!("(+{} more)", self.alerts.len() - 3));
        } else if self.alerts.len() > 1 {
            parts.push(format!("({} alerts in group)", self.alerts.len()));
        }

        parts.join("\n")
    }

    fn derive_actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();

        // Prometheus graph URL from the first alert with one. This points
        // at the underlying query so the operator can see the time series
        // that fired the alert.
        if let Some(url) = self
            .alerts
            .iter()
            .map(|a| a.generator_url.as_str())
            .find(|s| !s.is_empty())
        {
            actions.push(Action {
                label: "Open in Prometheus".to_string(),
                url: url.to_string(),
                open: true,
                ..Default::default()
            });
        }

        // Alertmanager itself (where you silence). Always included if we
        // know its URL — silencing is the most useful thing to do from a
        // phone while away from a desk.
        if !self.external_url.is_empty() {
            actions.push(Action {
                label: "Open Alertmanager".to_string(),
                url: self.external_url.clone(),
                open: true,
                ..Default::default()
            });
        }

        actions
    }

    fn derive_id(&self) -> String {
        // Stable, short, URL-safe id derived from groupKey. SHA-256 →
        // first 8 bytes → base64-url. 11 characters, plenty for collision
        // avoidance at our notification volume, and stable across process
        // restarts (unlike DefaultHasher / SipHash).
        //
        // If groupKey is empty (e.g. a hand-crafted test payload), the
        // id still derives deterministically — from the SHA of "" — and
        // dedup just collapses all empty-groupKey alerts together.
        let hash = Sha256::digest(self.group_key.as_bytes());
        let short = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hash[..8]);
        format!("am-{short}")
    }
}

fn non_empty(s: Option<&String>) -> Option<String> {
    s.filter(|s| !s.is_empty()).cloned()
}

/// One alert from the Alertmanager **v2 push API** (`POST /api/v2/alerts`).
///
/// This is the format Grafana sends when cross-notifier is configured as an
/// *external Alertmanager*: Grafana appends `/api/v2/alerts` to the base URL
/// you enter, so pointing it at `…/notify/alertmanager` results in POSTs to
/// `…/notify/alertmanager/api/v2/alerts`.
///
/// Unlike [`AlertmanagerWebhook`] (the webhook *receiver* format, which is a
/// pre-grouped object), the v2 push body is a flat JSON **array** of these
/// per-alert objects — there is no `groupKey`, `commonLabels`, `status`, or
/// `externalURL`. "Resolved" is not an explicit field: an alert is resolved
/// once its `endsAt` timestamp is at or before now (a firing alert carries an
/// `endsAt` in the future and is re-sent until it elapses).
///
/// Wire format reference:
///   <https://prometheus.io/docs/alerting/latest/alerts_api/>
///   PostableAlert: <https://pkg.go.dev/github.com/prometheus/alertmanager/api/v2/models>
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostableAlert {
    /// Identifying label set. `alertname` is required by the spec; the full
    /// set is what we fingerprint for the dedup id (mirroring how
    /// Alertmanager itself dedups identical alerts).
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Free-form context — `summary`/`description` build the title/message.
    #[serde(default)]
    pub annotations: HashMap<String, String>,
    /// RFC3339. Optional on the wire; unused for translation but kept for
    /// completeness / future use.
    #[serde(default)]
    pub starts_at: String,
    /// RFC3339. Optional. When present and in the past, the alert is
    /// resolved. Same URL-initialism casing note as the webhook fields.
    #[serde(default)]
    pub ends_at: String,
    /// Link back to the alert source (Prometheus graph, Grafana rule, …).
    ///
    /// Same casing quirk as the webhook's `generatorURL` — serde's
    /// `camelCase` would produce `generatorUrl`, which mismatches the wire
    /// format, so we rename explicitly.
    #[serde(default, rename = "generatorURL")]
    pub generator_url: String,
}

impl PostableAlert {
    /// Lossy translation to a `Notification`. `now` is the reference time for
    /// resolved-detection (injected rather than read from the clock so the
    /// translation is deterministically testable). Returns `None` when the
    /// alert has nothing displayable (no summary and no `alertname`).
    pub fn to_notification(&self, now: DateTime<Utc>) -> Option<Notification> {
        let title = self.derive_title()?;
        let resolved = self.is_resolved(now);
        let status = self.cross_notifier_status(resolved);
        let message = self.derive_message(resolved);
        let actions = self.derive_actions();
        let id = self.derive_id();

        Some(Notification {
            id,
            source: "alertmanager".to_string(),
            title,
            message,
            status,
            lifecycle: Some(if resolved {
                NotificationLifecycle::Resolved
            } else {
                NotificationLifecycle::Ongoing
            }),
            duration: if resolved { 0 } else { 5 },
            actions,
            // Keep alerts in notification-center history after they
            // auto-dismiss from the popup, same as the webhook path.
            store_on_expire: true,
            ..Default::default()
        })
    }

    /// An alert is resolved once its `endsAt` is at or before `now`. A firing
    /// alert carries an `endsAt` in the future (Grafana/Alertmanager re-send
    /// until it elapses). An empty or unparseable `endsAt` is treated as
    /// firing — better to over-notify than to silently swallow a page.
    fn is_resolved(&self, now: DateTime<Utc>) -> bool {
        match DateTime::parse_from_rfc3339(&self.ends_at) {
            // Alertmanager uses year 1 as its zero-time sentinel for an alert
            // with no real end. It means ongoing, not resolved in antiquity.
            Ok(ends) if ends.year() <= 1 => false,
            Ok(ends) => ends.with_timezone(&Utc) <= now,
            Err(_) => false,
        }
    }

    fn cross_notifier_status(&self, resolved: bool) -> String {
        if resolved {
            return "success".to_string();
        }
        // Same severity convention as the webhook path: `page` (gothab) and
        // `critical` (Prometheus mixin) are both page-worthy.
        match self
            .labels
            .get("severity")
            .map(|s| s.as_str())
            .unwrap_or("")
        {
            "page" | "critical" => "error".to_string(),
            "warning" => "warning".to_string(),
            _ => "info".to_string(),
        }
    }

    fn derive_title(&self) -> Option<String> {
        if let Some(s) = non_empty(self.annotations.get("summary")) {
            return Some(s);
        }
        if let Some(name) = non_empty(self.labels.get("alertname")) {
            return Some(format!("Alert: {name}"));
        }
        None
    }

    fn derive_message(&self, resolved: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        if resolved {
            parts.push("Resolved.".to_string());
        }
        if let Some(desc) = non_empty(self.annotations.get("description")) {
            parts.push(desc);
        } else if let Some(instance) = non_empty(self.labels.get("instance")) {
            parts.push(format!("on {instance}"));
        }
        parts.join("\n")
    }

    fn derive_actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        if !self.generator_url.is_empty() {
            actions.push(Action {
                label: "Open source".to_string(),
                url: self.generator_url.clone(),
                open: true,
                ..Default::default()
            });
        }
        actions
    }

    /// Stable dedup id derived from the alert's label set — the Alertmanager
    /// "fingerprint" concept. Labels are sorted (via `BTreeMap`) so ordering
    /// in the incoming JSON doesn't change the id, then hashed and truncated
    /// to a short base64-url string. Grafana re-sends the same firing alert
    /// on an interval with identical labels, so it maps to the same id and
    /// clients update rather than stack; the eventual resolved re-send (same
    /// labels, `endsAt` in the past) collapses onto that same notification.
    fn derive_id(&self) -> String {
        let sorted: BTreeMap<&String, &String> = self.labels.iter().collect();
        let mut hasher = Sha256::new();
        for (k, v) in sorted {
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
            hasher.update(b"\n");
        }
        let short =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hasher.finalize()[..8]);
        format!("am-{short}")
    }
}

/// Translate a batch of v2 postable alerts (one `POST /api/v2/alerts` body)
/// to notifications — one per alert. Alerts with nothing displayable are
/// skipped rather than failing the whole batch.
pub fn postable_alerts_to_notifications(
    alerts: &[PostableAlert],
    now: DateTime<Utc>,
) -> Vec<Notification> {
    alerts
        .iter()
        .filter_map(|a| a.to_notification(now))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a webhook with sensible defaults; tests override what they
    /// care about.
    fn sample_firing() -> AlertmanagerWebhook {
        AlertmanagerWebhook {
            version: "4".to_string(),
            group_key: "{}/{alertname=\"DiskFull\"}:{instance=\"db-1\"}".to_string(),
            status: "firing".to_string(),
            receiver: "cross-notifier".to_string(),
            group_labels: HashMap::new(),
            common_labels: HashMap::from([
                ("alertname".to_string(), "DiskFull".to_string()),
                ("severity".to_string(), "page".to_string()),
            ]),
            common_annotations: HashMap::from([
                (
                    "summary".to_string(),
                    "Disk usage on db-1 above 90%".to_string(),
                ),
                (
                    "description".to_string(),
                    "data dir at 91% — restore disk before WAL backs up".to_string(),
                ),
            ]),
            external_url: "https://alertmanager.example.com".to_string(),
            alerts: vec![Alert {
                status: "firing".to_string(),
                labels: HashMap::from([
                    ("alertname".to_string(), "DiskFull".to_string()),
                    ("instance".to_string(), "db-1".to_string()),
                    ("severity".to_string(), "page".to_string()),
                ]),
                annotations: HashMap::new(),
                starts_at: "2025-05-11T12:00:00Z".to_string(),
                ends_at: "0001-01-01T00:00:00Z".to_string(),
                generator_url: "https://prom.example.com/graph?...".to_string(),
                fingerprint: "abc123".to_string(),
            }],
        }
    }

    #[test]
    fn page_severity_maps_to_error() {
        let n = sample_firing().to_notification().unwrap();
        assert_eq!(n.status, "error");
        assert_eq!(n.title, "Disk usage on db-1 above 90%");
        assert!(n.message.contains("data dir at 91%"));
        assert_eq!(n.source, "alertmanager");
    }

    #[test]
    fn critical_severity_also_maps_to_error() {
        let mut w = sample_firing();
        w.common_labels
            .insert("severity".to_string(), "critical".to_string());
        assert_eq!(w.to_notification().unwrap().status, "error");
    }

    #[test]
    fn warning_severity_maps_to_warning() {
        let mut w = sample_firing();
        w.common_labels
            .insert("severity".to_string(), "warning".to_string());
        assert_eq!(w.to_notification().unwrap().status, "warning");
    }

    #[test]
    fn unknown_severity_falls_back_to_info() {
        let mut w = sample_firing();
        w.common_labels
            .insert("severity".to_string(), "notice".to_string());
        assert_eq!(w.to_notification().unwrap().status, "info");
    }

    #[test]
    fn missing_severity_falls_back_to_info() {
        let mut w = sample_firing();
        w.common_labels.remove("severity");
        assert_eq!(w.to_notification().unwrap().status, "info");
    }

    #[test]
    fn resolved_maps_to_success_regardless_of_severity() {
        let mut w = sample_firing();
        w.status = "resolved".to_string();
        // Severity stays "page" — but resolved wins.
        let n = w.to_notification().unwrap();
        assert_eq!(n.status, "success");
        assert_eq!(n.lifecycle, Some(NotificationLifecycle::Resolved));
        assert_eq!(n.duration, 0);
        assert!(n.message.starts_with("Resolved."));
    }

    #[test]
    fn missing_or_unknown_group_status_falls_back_to_alert_statuses() {
        for status in ["", "unexpected"] {
            let mut w = sample_firing();
            w.status = status.to_string();
            w.alerts[0].status = "resolved".to_string();
            assert_eq!(
                w.to_notification().unwrap().lifecycle,
                Some(NotificationLifecycle::Resolved)
            );
        }

        let mut mixed = sample_firing();
        mixed.status.clear();
        let mut resolved = mixed.alerts[0].clone();
        resolved.status = "resolved".to_string();
        mixed.alerts.push(resolved);
        assert_eq!(
            mixed.to_notification().unwrap().lifecycle,
            Some(NotificationLifecycle::Ongoing)
        );
    }

    #[test]
    fn title_falls_back_to_per_alert_summary_then_alertname() {
        let mut w = sample_firing();
        w.common_annotations.remove("summary");
        // Per-alert summary should win over alertname.
        w.alerts[0]
            .annotations
            .insert("summary".to_string(), "per-alert summary".to_string());
        assert_eq!(w.to_notification().unwrap().title, "per-alert summary");

        // Remove that too — alertname should kick in.
        w.alerts[0].annotations.remove("summary");
        assert_eq!(w.to_notification().unwrap().title, "Alert: DiskFull");
    }

    #[test]
    fn returns_some_even_when_only_alerts_count_is_known() {
        let mut w = sample_firing();
        w.common_annotations.remove("summary");
        w.common_labels.remove("alertname");
        w.alerts[0].labels.remove("alertname");
        w.alerts[0].annotations.remove("summary");
        // Should still produce a notification — "Alertmanager: 1 alert(s)".
        let n = w.to_notification().unwrap();
        assert!(n.title.starts_with("Alertmanager:"));
    }

    #[test]
    fn returns_none_when_completely_empty() {
        let w = AlertmanagerWebhook {
            version: String::new(),
            group_key: String::new(),
            status: "firing".to_string(),
            receiver: String::new(),
            group_labels: HashMap::new(),
            common_labels: HashMap::new(),
            common_annotations: HashMap::new(),
            external_url: String::new(),
            alerts: vec![],
        };
        assert!(w.to_notification().is_none());
    }

    #[test]
    fn id_is_stable_across_invocations() {
        // The whole point of deriving from groupKey is that re-fires of
        // the same alert group get the same id. If this test ever fails,
        // dedup on the client side will silently break.
        let w1 = sample_firing();
        let w2 = sample_firing();
        assert_eq!(w1.derive_id(), w2.derive_id());
    }

    #[test]
    fn different_group_keys_get_different_ids() {
        let w1 = sample_firing();
        let mut w2 = sample_firing();
        w2.group_key = "{}/{alertname=\"OtherAlert\"}".to_string();
        assert_ne!(w1.derive_id(), w2.derive_id());
    }

    #[test]
    fn actions_link_to_prometheus_and_alertmanager() {
        let n = sample_firing().to_notification().unwrap();
        let labels: Vec<&str> = n.actions.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(labels, vec!["Open in Prometheus", "Open Alertmanager"]);
        assert!(n.actions[0].url.starts_with("https://prom"));
        assert!(n.actions[1].url.starts_with("https://alertmanager"));
        assert!(n.actions[0].open);
        assert!(n.actions[1].open);
    }

    #[test]
    fn message_summarises_multi_alert_group() {
        let mut w = sample_firing();
        w.common_annotations.remove("description");
        // Build a group of 5 alerts so the +N-more branch fires.
        for i in 0..4 {
            w.alerts.push(Alert {
                status: "firing".to_string(),
                labels: HashMap::from([("instance".to_string(), format!("db-{i}"))]),
                annotations: HashMap::new(),
                starts_at: String::new(),
                ends_at: String::new(),
                generator_url: String::new(),
                fingerprint: String::new(),
            });
        }
        let n = w.to_notification().unwrap();
        assert!(n.message.contains("+2 more"), "message: {}", n.message);
    }

    /// Deserialize from a representative Alertmanager v4 payload to make
    /// sure the struct shape matches the wire format exactly.
    #[test]
    fn deserializes_real_alertmanager_payload() {
        let raw = r#"{
            "version": "4",
            "groupKey": "{}/{alertname=\"DiskFull\"}:{instance=\"db-1\"}",
            "truncatedAlerts": 0,
            "status": "firing",
            "receiver": "cross-notifier",
            "groupLabels": {"alertname": "DiskFull"},
            "commonLabels": {"alertname": "DiskFull", "severity": "page"},
            "commonAnnotations": {
                "summary": "Disk usage on db-1 above 90%",
                "description": "data dir at 91%"
            },
            "externalURL": "https://alertmanager.example.com",
            "alerts": [{
                "status": "firing",
                "labels": {"alertname": "DiskFull", "instance": "db-1"},
                "annotations": {},
                "startsAt": "2025-05-11T12:00:00Z",
                "endsAt": "0001-01-01T00:00:00Z",
                "generatorURL": "https://prom.example.com/graph?...",
                "fingerprint": "abc123"
            }]
        }"#;
        let w: AlertmanagerWebhook = serde_json::from_str(raw).expect("deserialize");
        // Spot-check that the URL-initialism fields land where we expect
        // — these are renamed explicitly because serde's camelCase
        // rename produces `externalUrl`/`generatorUrl`, neither of which
        // match Alertmanager's wire format. If this test ever passes
        // with empty strings the actions in the resulting notification
        // will silently drop.
        assert_eq!(w.external_url, "https://alertmanager.example.com");
        assert_eq!(
            w.alerts[0].generator_url,
            "https://prom.example.com/graph?..."
        );

        let n = w.to_notification().expect("translate");
        assert_eq!(n.title, "Disk usage on db-1 above 90%");
        assert_eq!(n.status, "error");
        // And the action buttons should have been built from those URLs.
        assert_eq!(n.actions.len(), 2);
        assert_eq!(n.actions[0].url, "https://prom.example.com/graph?...");
        assert_eq!(n.actions[1].url, "https://alertmanager.example.com");
    }
}

#[cfg(test)]
mod v2_tests {
    //! Tests for the Alertmanager v2 push API path (`POST /api/v2/alerts`,
    //! the format Grafana sends as an external Alertmanager).

    use super::*;
    use chrono::TimeZone;

    /// A fixed reference "now" so resolved-detection is deterministic.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 5, 11, 12, 0, 0).unwrap()
    }

    /// A firing page alert with an `endsAt` in the future (as Grafana sends
    /// while the alert is active). Tests override what they care about.
    fn sample_firing() -> PostableAlert {
        PostableAlert {
            labels: HashMap::from([
                ("alertname".to_string(), "DiskFull".to_string()),
                ("severity".to_string(), "page".to_string()),
                ("instance".to_string(), "db-1".to_string()),
            ]),
            annotations: HashMap::from([
                (
                    "summary".to_string(),
                    "Disk usage on db-1 above 90%".to_string(),
                ),
                (
                    "description".to_string(),
                    "data dir at 91% — restore disk before WAL backs up".to_string(),
                ),
            ]),
            starts_at: "2025-05-11T11:59:00Z".to_string(),
            // 5 minutes in the future relative to `now()` → still firing.
            ends_at: "2025-05-11T12:05:00Z".to_string(),
            generator_url: "https://grafana.example.com/alerting/grafana/abc/view".to_string(),
        }
    }

    #[test]
    fn firing_page_maps_to_error_with_summary_and_action() {
        let n = sample_firing().to_notification(now()).unwrap();
        assert_eq!(n.status, "error");
        assert_eq!(n.title, "Disk usage on db-1 above 90%");
        assert!(n.message.contains("data dir at 91%"));
        assert!(!n.message.starts_with("Resolved."));
        assert_eq!(n.source, "alertmanager");
        assert!(n.store_on_expire);
        assert_eq!(n.actions.len(), 1);
        assert_eq!(n.actions[0].label, "Open source");
        assert!(n.actions[0].url.starts_with("https://grafana"));
        assert!(n.actions[0].open);
    }

    #[test]
    fn critical_severity_also_maps_to_error() {
        let mut a = sample_firing();
        a.labels
            .insert("severity".to_string(), "critical".to_string());
        assert_eq!(a.to_notification(now()).unwrap().status, "error");
    }

    #[test]
    fn warning_severity_maps_to_warning() {
        let mut a = sample_firing();
        a.labels
            .insert("severity".to_string(), "warning".to_string());
        assert_eq!(a.to_notification(now()).unwrap().status, "warning");
    }

    #[test]
    fn missing_or_unknown_severity_falls_back_to_info() {
        let mut a = sample_firing();
        a.labels.remove("severity");
        assert_eq!(a.to_notification(now()).unwrap().status, "info");
        a.labels
            .insert("severity".to_string(), "notice".to_string());
        assert_eq!(a.to_notification(now()).unwrap().status, "info");
    }

    #[test]
    fn ends_at_in_past_is_resolved() {
        let mut a = sample_firing();
        a.ends_at = "2025-05-11T11:55:00Z".to_string(); // 5 min before now
        let n = a.to_notification(now()).unwrap();
        assert_eq!(n.status, "success");
        assert!(n.message.starts_with("Resolved."));
    }

    #[test]
    fn ends_at_in_future_is_still_firing() {
        // Explicit guard against an off-by-sign in is_resolved.
        assert_eq!(
            sample_firing().to_notification(now()).unwrap().status,
            "error"
        );
    }

    #[test]
    fn empty_bad_or_year_one_ends_at_is_treated_as_firing() {
        let mut a = sample_firing();
        for ends_at in ["", "not-a-timestamp", "0001-01-01T00:00:00Z"] {
            a.ends_at = ends_at.to_string();
            let n = a.to_notification(now()).unwrap();
            assert_eq!(n.status, "error");
            assert_eq!(n.lifecycle, Some(NotificationLifecycle::Ongoing));
            assert_eq!(n.duration, 5);
        }
    }

    #[test]
    fn title_falls_back_to_alertname_then_none() {
        let mut a = sample_firing();
        a.annotations.remove("summary");
        assert_eq!(a.to_notification(now()).unwrap().title, "Alert: DiskFull");

        // No summary and no alertname → nothing displayable.
        a.labels.remove("alertname");
        assert!(a.to_notification(now()).is_none());
    }

    #[test]
    fn message_falls_back_to_instance_when_no_description() {
        let mut a = sample_firing();
        a.annotations.remove("description");
        let n = a.to_notification(now()).unwrap();
        assert_eq!(n.message, "on db-1");
    }

    #[test]
    fn id_is_stable_across_resends_and_label_order() {
        // A re-send carries identical labels (possibly reordered) → same id,
        // so clients update rather than stack.
        let a1 = sample_firing();
        let mut a2 = PostableAlert {
            labels: HashMap::new(),
            ..sample_firing()
        };
        // Insert the same labels in a different order.
        a2.labels.insert("instance".to_string(), "db-1".to_string());
        a2.labels.insert("severity".to_string(), "page".to_string());
        a2.labels
            .insert("alertname".to_string(), "DiskFull".to_string());
        assert_eq!(a1.derive_id(), a2.derive_id());

        // The firing and resolved re-sends share labels → same id, so the
        // resolved update collapses onto the firing notification.
        let mut resolved = sample_firing();
        resolved.ends_at = "2025-05-11T11:55:00Z".to_string();
        assert_eq!(a1.derive_id(), resolved.derive_id());
    }

    #[test]
    fn different_labels_get_different_ids() {
        let a1 = sample_firing();
        let mut a2 = sample_firing();
        a2.labels.insert("instance".to_string(), "db-2".to_string());
        assert_ne!(a1.derive_id(), a2.derive_id());
    }

    #[test]
    fn batch_skips_undisplayable_and_translates_the_rest() {
        let good = sample_firing();
        let bad = PostableAlert {
            labels: HashMap::new(),
            annotations: HashMap::new(),
            starts_at: String::new(),
            ends_at: String::new(),
            generator_url: String::new(),
        };
        let out = postable_alerts_to_notifications(&[good, bad], now());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "Disk usage on db-1 above 90%");
    }

    /// Deserialize a representative v2 array to lock the wire shape, incl.
    /// the `generatorURL` casing override.
    #[test]
    fn deserializes_real_v2_alerts_array() {
        let raw = r#"[
            {
                "labels": {"alertname": "DiskFull", "severity": "page", "instance": "db-1"},
                "annotations": {"summary": "Disk usage on db-1 above 90%", "description": "data dir at 91%"},
                "startsAt": "2025-05-11T11:59:00Z",
                "endsAt": "2025-05-11T12:05:00Z",
                "generatorURL": "https://grafana.example.com/alerting/grafana/abc/view"
            }
        ]"#;
        let alerts: Vec<PostableAlert> = serde_json::from_str(raw).expect("deserialize");
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].generator_url,
            "https://grafana.example.com/alerting/grafana/abc/view"
        );
        let n = alerts[0].to_notification(now()).expect("translate");
        assert_eq!(n.title, "Disk usage on db-1 above 90%");
        assert_eq!(n.status, "error");
        assert_eq!(n.actions.len(), 1);
    }

    /// An empty array deserializes and translates to zero notifications
    /// (Grafana sends these as heartbeats when nothing is firing).
    #[test]
    fn empty_array_yields_no_notifications() {
        let alerts: Vec<PostableAlert> = serde_json::from_str("[]").expect("deserialize");
        assert!(postable_alerts_to_notifications(&alerts, now()).is_empty());
    }
}
