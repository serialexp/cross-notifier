// Repeated notifications, grouped.
//
// A repeat is another arrival of the same notification: same server, source
// and title (the message may differ). Notifications with a stable id never
// repeat: exclusive and ongoing ones update in place instead. The center
// draws a group as one card at its newest arrival, and a toast still on
// screen counts the repeats that arrive while it shows.

use std::collections::HashMap;

use chrono::{DateTime, Local, Utc};

use crate::notification::NotificationPayload;
use crate::store::StoredNotification;

/// Arrivals an expanded group lists one by one; older ones share one line.
pub const LISTED_ARRIVALS: usize = 5;

/// What makes two notifications the same notification.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepeatKey {
    server_key: String,
    source: String,
    title: String,
}

/// The repeat key of a notification, or `None` for one with a stable id,
/// which updates in place and so never repeats.
pub fn repeat_key(server_key: &str, payload: &NotificationPayload) -> Option<RepeatKey> {
    payload.id.is_empty().then(|| RepeatKey {
        server_key: server_key.to_string(),
        source: payload.source.clone(),
        title: payload.title.clone(),
    })
}

fn stored_key(n: &StoredNotification) -> Option<RepeatKey> {
    if n.ongoing {
        None
    } else {
        repeat_key(&n.server_key, &n.payload)
    }
}

/// One card in the center: a notification and its repeats, newest first.
#[derive(Debug)]
pub struct Group<'a> {
    pub arrivals: Vec<&'a StoredNotification>,
}

impl<'a> Group<'a> {
    /// The newest arrival, which the card shows and whose actions it runs.
    pub fn newest(&self) -> &'a StoredNotification {
        self.arrivals[0]
    }

    pub fn oldest(&self) -> &'a StoredNotification {
        self.arrivals[self.arrivals.len() - 1]
    }

    pub fn count(&self) -> usize {
        self.arrivals.len()
    }

    pub fn ids(&self) -> Vec<i64> {
        self.arrivals.iter().map(|n| n.id).collect()
    }

    /// The group's repeat key; `None` for a notification that never repeats.
    pub fn key(&self) -> Option<RepeatKey> {
        stored_key(self.newest())
    }
}

/// Group stored notifications into center cards, newest first. A group sits
/// at its newest arrival.
pub fn group(notifications: &[StoredNotification]) -> Vec<Group<'_>> {
    let mut sorted: Vec<&StoredNotification> = notifications.iter().collect();
    sorted.sort_by_key(|n| std::cmp::Reverse((n.created_at, n.id)));

    let mut groups: Vec<Group> = Vec::new();
    let mut by_key: HashMap<RepeatKey, usize> = HashMap::new();
    for n in sorted {
        match stored_key(n) {
            Some(key) => match by_key.get(&key) {
                Some(&i) => groups[i].arrivals.push(n),
                None => {
                    by_key.insert(key, groups.len());
                    groups.push(Group { arrivals: vec![n] });
                }
            },
            None => groups.push(Group { arrivals: vec![n] }),
        }
    }
    groups
}

/// The stored arrivals an action on `id` completes: `id` itself, and every
/// other arrival of the same notification carrying exactly the same actions
/// (same labels, URLs, methods, headers and bodies). Arrivals whose actions
/// differ, or whose response window closed, stay.
pub fn completed_with(notifications: &[StoredNotification], id: i64) -> Vec<i64> {
    let Some(done) = notifications.iter().find(|n| n.id == id) else {
        return Vec::new();
    };
    let Some(key) = stored_key(done) else {
        return vec![id];
    };
    notifications
        .iter()
        .filter(|n| {
            n.id == id
                || (!n.timed_out
                    && n.payload.actions == done.payload.actions
                    && stored_key(n).as_ref() == Some(&key))
        })
        .map(|n| n.id)
        .collect()
}

/// Local wall-clock time of an arrival: "14:03" today, "Dec 9 14:03" before.
pub fn clock(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let at = at.with_timezone(&Local);
    if at.date_naive() == now.with_timezone(&Local).date_naive() {
        at.format("%H:%M").to_string()
    } else {
        at.format("%b %-d %H:%M").to_string()
    }
}

/// The metadata line's repeat note: "7× since 09:12".
pub fn since_note(group: &Group, now: DateTime<Utc>) -> String {
    format!(
        "{}× since {}",
        group.count(),
        clock(group.oldest().created_at, now)
    )
}

/// The line summing up arrivals past [`LISTED_ARRIVALS`]: "+ 2 earlier,
/// from 09:12". `None` when every arrival is listed.
pub fn earlier_note(group: &Group, now: DateTime<Utc>) -> Option<String> {
    let hidden = group.count().saturating_sub(LISTED_ARRIVALS);
    (hidden > 0).then(|| {
        format!(
            "+ {hidden} earlier, from {}",
            clock(group.oldest().created_at, now)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn payload(source: &str, title: &str, message: &str) -> NotificationPayload {
        let mut payload: NotificationPayload = serde_json::from_str("{}").unwrap();
        payload.source = source.to_string();
        payload.title = title.to_string();
        payload.message = message.to_string();
        payload
    }

    fn action(url: &str) -> crate::notification::Action {
        crate::notification::Action {
            label: "Renew".into(),
            url: url.into(),
            method: "POST".into(),
            headers: Default::default(),
            body: String::new(),
            open: false,
        }
    }

    #[test]
    fn an_action_completes_every_arrival_with_the_same_actions() {
        let at = Utc::now();
        let with = |url: &str| {
            let mut p = payload("aws", "Renewed", "");
            p.actions = vec![action(url)];
            p
        };
        let mut timed_out = stored(5, "s", with("https://a"), at);
        timed_out.timed_out = true;
        let notifications = [
            stored(1, "s", with("https://a"), at),
            stored(2, "s", with("https://b"), at),
            stored(3, "s", with("https://a"), at),
            stored(4, "other", with("https://a"), at),
            timed_out,
        ];
        assert_eq!(completed_with(&notifications, 3), [1, 3]);
        assert_eq!(completed_with(&notifications, 2), [2]);
        assert_eq!(completed_with(&notifications, 9), Vec::<i64>::new());

        let mut with_id = stored(6, "s", with("https://a"), at);
        with_id.payload.id = "x".into();
        assert_eq!(completed_with(&[with_id], 6), [6]);
    }

    fn stored(
        id: i64,
        server: &str,
        payload: NotificationPayload,
        at: DateTime<Utc>,
    ) -> StoredNotification {
        StoredNotification {
            id,
            payload,
            server_key: server.to_string(),
            server_label: server.to_string(),
            ongoing: false,
            last_notified_at: None,
            created_at: at,
            timed_out: false,
            errored_actions: Default::default(),
        }
    }

    fn base() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 5, 0, 0).unwrap()
    }

    fn ids(groups: &[Group]) -> Vec<Vec<i64>> {
        groups.iter().map(Group::ids).collect()
    }

    #[test]
    fn same_server_source_and_title_group_even_when_the_message_differs() {
        let t = base();
        let list = [
            stored(1, "s", payload("aws", "Credentials renewed", "a"), t),
            stored(
                2,
                "s",
                payload("aws", "Credentials renewed", "b"),
                t + Duration::minutes(30),
            ),
            stored(
                3,
                "s",
                payload("aws", "Credentials renewed", "c"),
                t + Duration::minutes(60),
            ),
        ];
        let groups = group(&list);
        assert_eq!(ids(&groups), vec![vec![3, 2, 1]]);
        assert_eq!(groups[0].newest().payload.message, "c");
        assert_eq!(groups[0].oldest().id, 1);
    }

    #[test]
    fn a_different_server_source_or_title_is_a_different_notification() {
        let t = base();
        let list = [
            stored(1, "s", payload("aws", "Renewed", ""), t),
            stored(2, "other", payload("aws", "Renewed", ""), t),
            stored(3, "s", payload("gcp", "Renewed", ""), t),
            stored(4, "s", payload("aws", "Expired", ""), t),
        ];
        assert_eq!(group(&list).len(), 4);
    }

    #[test]
    fn notifications_with_a_stable_id_never_group() {
        let t = base();
        let mut exclusive = payload("ci", "Approve deploy?", "");
        exclusive.id = "x-1".into();
        let mut other = exclusive.clone();
        other.id = "x-2".into();
        let mut ongoing = stored(3, "s", payload("am", "Disk full", ""), t);
        ongoing.ongoing = true;
        let list = [
            stored(1, "s", exclusive, t),
            stored(2, "s", other, t),
            ongoing,
            stored(4, "s", payload("am", "Disk full", ""), t),
        ];
        assert_eq!(group(&list).len(), 4);
    }

    #[test]
    fn groups_are_newest_first_and_sit_at_their_newest_arrival() {
        let t = base();
        let list = [
            stored(1, "s", payload("aws", "Renewed", ""), t),
            stored(
                2,
                "s",
                payload("ci", "Build failed", ""),
                t + Duration::minutes(10),
            ),
            stored(
                3,
                "s",
                payload("aws", "Renewed", ""),
                t + Duration::minutes(30),
            ),
            stored(
                4,
                "s",
                payload("cal", "Standup", ""),
                t + Duration::minutes(20),
            ),
        ];
        assert_eq!(ids(&group(&list)), vec![vec![3, 1], vec![4], vec![2]]);
    }

    #[test]
    fn notes_count_every_arrival_and_sum_up_the_unlisted_ones() {
        let t = base();
        let list: Vec<_> = (0..7)
            .map(|i| {
                stored(
                    i + 1,
                    "s",
                    payload("uptime", "Health check failed", ""),
                    t + Duration::minutes(30 * i),
                )
            })
            .collect();
        let groups = group(&list);
        let now = t + Duration::hours(4);
        let first = clock(t, now);
        assert_eq!(since_note(&groups[0], now), format!("7× since {first}"));
        assert_eq!(
            earlier_note(&groups[0], now),
            Some(format!("+ 2 earlier, from {first}"))
        );

        let five = group(&list[..LISTED_ARRIVALS]);
        assert_eq!(earlier_note(&five[0], now), None);
    }

    #[test]
    fn clock_names_the_day_only_before_today() {
        let now = Utc::now();
        let today = now.with_timezone(&Local).format("%H:%M").to_string();
        assert_eq!(clock(now, now), today);
        let earlier = now - Duration::days(3);
        let label = clock(earlier, now);
        assert!(label.ends_with(&earlier.with_timezone(&Local).format(" %H:%M").to_string()));
        assert!(label.len() > today.len(), "{label}");
    }
}
