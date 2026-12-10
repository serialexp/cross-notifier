// Do Not Disturb: while on, new notifications are stored in the center but
// don't pop up or play a sound.
//
// Set from the tray's "Do Not Disturb" submenu (Off / For 1 Hour / Until
// Tomorrow Morning / Until Turned Off) or the center footer's switch, and
// persisted next to the notification store so it survives a restart. A timed
// choice switches itself off once its end time passes.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// The local hour "Until Tomorrow Morning" ends at.
const MORNING_HOUR: u32 = 9;

/// One of the tray submenu's choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DndChoice {
    #[default]
    Off,
    ForOneHour,
    UntilTomorrowMorning,
    UntilTurnedOff,
}

impl DndChoice {
    /// Every choice, in menu order.
    pub const ALL: [DndChoice; 4] = [
        DndChoice::Off,
        DndChoice::ForOneHour,
        DndChoice::UntilTomorrowMorning,
        DndChoice::UntilTurnedOff,
    ];

    /// The choice's label in the tray submenu.
    pub fn label(self) -> &'static str {
        match self {
            DndChoice::Off => "Off",
            DndChoice::ForOneHour => "For 1 Hour",
            DndChoice::UntilTomorrowMorning => "Until Tomorrow Morning",
            DndChoice::UntilTurnedOff => "Until Turned Off",
        }
    }
}

/// The Do Not Disturb setting: what was picked, and when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dnd {
    choice: DndChoice,
    /// End of a timed choice; `None` for Off and Until Turned Off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<DateTime<Utc>>,
}

impl Dnd {
    /// Do Not Disturb set to `choice` at `now`. The time zone of `now` decides
    /// what "tomorrow morning" means.
    pub fn new<Tz: TimeZone>(choice: DndChoice, now: DateTime<Tz>) -> Self {
        let until = match choice {
            DndChoice::Off | DndChoice::UntilTurnedOff => None,
            DndChoice::ForOneHour => Some(now.with_timezone(&Utc) + Duration::hours(1)),
            DndChoice::UntilTomorrowMorning => Some(next_morning(&now)),
        };
        Self { choice, until }
    }

    /// The choice in effect at `now`: a timed choice whose end has passed is
    /// Off.
    pub fn choice(&self, now: DateTime<Utc>) -> DndChoice {
        match self.until {
            Some(until) if until <= now => DndChoice::Off,
            _ => self.choice,
        }
    }

    /// Whether popups are held at `now`.
    pub fn is_on(&self, now: DateTime<Utc>) -> bool {
        self.choice(now) != DndChoice::Off
    }

    /// When a timed choice ends, while it hasn't yet at `now`.
    pub fn ends_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.until.filter(|until| *until > now)
    }

    /// The tray's "Do Not Disturb" item: plain when off, with the end time
    /// (in the time zone of `now`) or "on" otherwise.
    pub fn tray_label<Tz: TimeZone>(&self, now: DateTime<Tz>) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        let tz = now.timezone();
        let now = now.with_timezone(&Utc);
        if !self.is_on(now) {
            return "Do Not Disturb".to_string();
        }
        match self.ends_at(now) {
            Some(until) => format!(
                "Do Not Disturb · until {}",
                until.with_timezone(&tz).format("%H:%M")
            ),
            None => "Do Not Disturb · on".to_string(),
        }
    }

    /// Where the setting is kept: next to the notification store.
    pub fn default_path() -> PathBuf {
        let config_dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        config_dir.join("cross-notifier").join("dnd.json")
    }

    /// Read the setting from `path`; Off when it's missing or unreadable.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(data) => serde_json::from_str(&data).unwrap_or_else(|e| {
                warn!("Failed to parse {}: {}", path.display(), e);
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(self) {
            Ok(data) => {
                if let Err(e) = std::fs::write(path, data) {
                    warn!("Failed to save {}: {}", path.display(), e);
                }
            }
            Err(e) => warn!("Failed to serialize do not disturb: {}", e),
        }
    }
}

/// The first 09:00 in `now`'s time zone after `now`.
fn next_morning<Tz: TimeZone>(now: &DateTime<Tz>) -> DateTime<Utc> {
    let morning = NaiveTime::from_hms_opt(MORNING_HOUR, 0, 0).expect("valid time");
    let tz = now.timezone();
    let mut date = now.date_naive();
    loop {
        // `earliest` settles a DST overlap; a day where 09:00 doesn't exist
        // (no real zone skips it) falls through to the next one.
        if let Some(at) = tz.from_local_datetime(&date.and_time(morning)).earliest()
            && at > *now
        {
            return at.with_timezone(&Utc);
        }
        date = date.succ_opt().expect("date in range");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn tz() -> FixedOffset {
        FixedOffset::east_opt(9 * 3600).unwrap()
    }

    fn at(day: u32, h: u32, m: u32) -> DateTime<FixedOffset> {
        tz().with_ymd_and_hms(2026, 12, day, h, m, 0).unwrap()
    }

    fn utc(t: DateTime<FixedOffset>) -> DateTime<Utc> {
        t.with_timezone(&Utc)
    }

    #[test]
    fn off_is_off() {
        let dnd = Dnd::default();
        assert!(!dnd.is_on(utc(at(10, 12, 0))));
        assert_eq!(dnd.ends_at(utc(at(10, 12, 0))), None);
        assert_eq!(dnd.tray_label(at(10, 12, 0)), "Do Not Disturb");
    }

    #[test]
    fn one_hour_ends_an_hour_later() {
        let dnd = Dnd::new(DndChoice::ForOneHour, at(10, 16, 35));
        assert!(dnd.is_on(utc(at(10, 17, 34))));
        assert_eq!(dnd.ends_at(utc(at(10, 16, 35))), Some(utc(at(10, 17, 35))));
        assert_eq!(
            dnd.tray_label(at(10, 16, 40)),
            "Do Not Disturb · until 17:35"
        );
        assert_eq!(dnd.choice(utc(at(10, 17, 0))), DndChoice::ForOneHour);
    }

    #[test]
    fn a_timed_choice_switches_itself_off() {
        let dnd = Dnd::new(DndChoice::ForOneHour, at(10, 16, 35));
        let later = at(10, 17, 35);
        assert!(!dnd.is_on(utc(later)));
        assert_eq!(dnd.choice(utc(later)), DndChoice::Off);
        assert_eq!(dnd.ends_at(utc(later)), None);
        assert_eq!(dnd.tray_label(later), "Do Not Disturb");
    }

    #[test]
    fn tomorrow_morning_is_the_next_nine_oclock() {
        // In the evening: the next day.
        let evening = Dnd::new(DndChoice::UntilTomorrowMorning, at(10, 22, 0));
        assert_eq!(evening.ends_at(utc(at(10, 22, 0))), Some(utc(at(11, 9, 0))));
        assert_eq!(
            evening.tray_label(at(10, 22, 0)),
            "Do Not Disturb · until 09:00"
        );
        // After midnight but before nine: later the same day.
        let night = Dnd::new(DndChoice::UntilTomorrowMorning, at(11, 2, 0));
        assert_eq!(night.ends_at(utc(at(11, 2, 0))), Some(utc(at(11, 9, 0))));
        // At nine exactly: the next day.
        let nine = Dnd::new(DndChoice::UntilTomorrowMorning, at(11, 9, 0));
        assert_eq!(nine.ends_at(utc(at(11, 9, 0))), Some(utc(at(12, 9, 0))));
    }

    #[test]
    fn until_turned_off_has_no_end() {
        let dnd = Dnd::new(DndChoice::UntilTurnedOff, at(10, 12, 0));
        assert!(dnd.is_on(utc(at(20, 12, 0))));
        assert_eq!(dnd.ends_at(utc(at(10, 12, 0))), None);
        assert_eq!(dnd.tray_label(at(10, 12, 0)), "Do Not Disturb · on");
    }

    #[test]
    fn it_survives_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("dnd.json");
        assert_eq!(Dnd::load(&path), Dnd::default());
        let dnd = Dnd::new(DndChoice::ForOneHour, at(10, 16, 35));
        dnd.save(&path);
        assert_eq!(Dnd::load(&path), dnd);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Dnd::load(&path), Dnd::default());
    }
}
