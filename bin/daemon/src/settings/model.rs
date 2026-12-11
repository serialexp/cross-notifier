//! What the settings window edits, apart from drawing it: the config, the
//! values the view shows, the server drafts and the rule list, and the
//! words every row reports. Saving as you go: each change writes into
//! `config` and asks for a save; the window decides when to write it.

use std::collections::HashMap;
use std::path::Path;

use regex::Regex;
use wgpu_gameui::{PageBadge, PageBadgeTone, SettingStatusTone, SettingsValues};

use super::schema::*;
use crate::config::{
    CalendarConfig, CalendarSource, Config, DailySummarySettings, NotificationRule, RuleAction,
    Server, TrayIconStyle,
};
use crate::server::ConnectionState;
use cross_notifier_calendar::{
    KIND_CALDAV, KIND_ICS_FILE, KIND_ICS_URL, fingerprint as calendar_fingerprint, strip_auth,
};

/// What a row reports: its dot, its word, and the line after it.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub tone: SettingStatusTone,
    pub label: String,
    pub detail: Option<String>,
}

impl Status {
    fn new(tone: SettingStatusTone, label: &str, detail: Option<String>) -> Self {
        Self {
            tone,
            label: label.to_owned(),
            detail,
        }
    }
}

/// Why `url` is no server address; `None` while it is one.
pub fn url_error(url: &str) -> Option<&'static str> {
    if url.is_empty() {
        Some("Address is empty.")
    } else if url.starts_with("ws://") || url.starts_with("wss://") {
        None
    } else {
        Some("Address must start with ws:// or wss://.")
    }
}

/// Why `pattern` is no regex the rules can match with; `None` while it is
/// one (an empty pattern matches everything).
pub fn regex_error(pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    let error = Regex::new(pattern).err()?.to_string();
    // A parse error spans lines (the pattern, a caret under the fault, then
    // "error: <why>"); the why is what fits a field's error line.
    let reason = error
        .lines()
        .find_map(|line| line.trim().strip_prefix("error: "))
        .map(str::to_owned)
        .unwrap_or_else(|| error.lines().last().unwrap_or_default().trim().to_owned());
    Some(format!("Not a valid regex: {reason}"))
}

/// A 24-hour "HH:MM" time.
pub fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (hour, minute) = text.trim().split_once(':')?;
    if hour.is_empty() || hour.len() > 2 || minute.len() != 2 {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

fn format_time(hour: u32, minute: u32) -> String {
    format!("{hour:02}:{minute:02}")
}

/// `n` of `one`, pluralised with an s.
fn count(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// The outcome of the Test key for one exact address and secret.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerTest {
    Running,
    Passed,
    Failed(String),
}

/// One server of the list: what is saved, and what its editor holds.
#[derive(Clone, Debug)]
pub struct ServerItem {
    /// The list's key for it, stable while the window is open.
    pub key: u64,
    /// What the config holds; `None` until Done first saves it.
    pub saved: Option<Server>,
    /// What the editor shows; the saved values until they are edited.
    pub draft: Server,
    /// Saved with a new address or secret, and no word yet from the client
    /// started with them.
    pub reconnecting: bool,
}

impl ServerItem {
    pub fn is_new(&self) -> bool {
        self.saved.is_none()
    }

    /// Whether the editor holds values Done would save.
    pub fn is_dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.draft)
    }
}

/// One rule of the list. Its fields are `config.rules.rules` at the same
/// place: rules apply as they are typed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RuleItem {
    pub key: u64,
    /// Added since the window opened and not yet Done.
    pub new: bool,
}

/// A calendar a connected server pushes.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerFeed {
    pub server: String,
    pub kind: String,
    pub label: String,
    pub fingerprint: String,
}

pub const ACTIONS: [(RuleAction, &str); 3] = [
    (RuleAction::Normal, "Normal"),
    (RuleAction::Silent, "Silent"),
    (RuleAction::Dismiss, "Dismiss"),
];

pub fn action_label(action: &RuleAction) -> &'static str {
    ACTIONS
        .iter()
        .find(|(each, _)| each == action)
        .map_or("Normal", |(_, label)| label)
}

/// How a sound reads: a built-in by its name, a file by its file name.
pub fn sound_label(sound: &str) -> String {
    Path::new(sound).file_name().map_or_else(
        || sound.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub struct Model {
    /// What is saved, and what the daemon runs with once it is.
    pub config: Config,
    pub values: SettingsValues,
    pub servers: Vec<ServerItem>,
    pub rules: Vec<RuleItem>,
    pub editing_server: Option<u64>,
    pub editing_rule: Option<u64>,
    /// The daemon's connections as of this frame, by address.
    pub connections: HashMap<String, ConnectionState>,
    /// Test key outcomes, by the exact (address, secret) tested, so a
    /// result never speaks for values the editor no longer holds.
    pub tests: HashMap<(String, String), ServerTest>,
    next_key: u64,
    /// Changed since the last save.
    unsaved: bool,
    /// Counts the changes to `config`, so the window can wait for the last
    /// of a run of them before saving.
    revision: u64,
}

impl Model {
    pub fn new(
        config: Config,
        autostart: bool,
        connections: HashMap<String, ConnectionState>,
    ) -> Self {
        let mut model = Self {
            values: SettingsValues::new(SCHEMA),
            servers: Vec::new(),
            rules: Vec::new(),
            editing_server: None,
            editing_rule: None,
            connections,
            tests: HashMap::new(),
            next_key: 1,
            unsaved: false,
            revision: 0,
            config,
        };
        model.servers = (model.config.servers.clone().into_iter())
            .map(|server| ServerItem {
                key: model.take_key(),
                saved: Some(server.clone()),
                draft: server,
                reconnecting: false,
            })
            .collect();
        model.rules = (0..model.config.rules.rules.len())
            .map(|_| RuleItem {
                key: model.take_key(),
                new: false,
            })
            .collect();
        model.read_values(autostart);
        model
    }

    fn take_key(&mut self) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        key
    }

    /// Show the config in the view's values.
    fn read_values(&mut self, autostart: bool) {
        let config = &self.config;
        let values = &mut self.values;
        values.set(CLIENT_NAME, config.name.as_str().into());
        values.set(
            ONGOING_RENOTIFY,
            f64::from(config.ongoing_renotify_minutes).into(),
        );
        values.set(STARTUP_AUTO, autostart.into());
        let tray = match config.tray_icon_style {
            TrayIconStyle::Auto => "auto",
            TrayIconStyle::Light => "light",
            TrayIconStyle::Dark => "dark",
        };
        values.set(TRAY_ICON, tray.into());
        values.set(DEBUG_METRICS, config.debug_font_metrics.into());
        values.set(RULES_ENABLED, config.rules.enabled.into());

        values.set(CAL_ON, config.calendar.is_some().into());
        let Some(calendar) = &config.calendar else {
            return;
        };
        let (source, address, user, password, path) = match &calendar.source {
            CalendarSource::CalDav {
                endpoint,
                user,
                password,
            } => (
                SOURCE_CALDAV,
                endpoint.as_str(),
                user.as_str(),
                password.as_str(),
                "",
            ),
            CalendarSource::IcsUrl {
                url,
                user,
                password,
            } => (
                SOURCE_ICS_URL,
                url.as_str(),
                user.as_str(),
                password.as_str(),
                "",
            ),
            CalendarSource::IcsFile { path } => (SOURCE_ICS_FILE, "", "", "", path.as_str()),
        };
        values.set(CAL_SOURCE, source.into());
        values.set(CAL_URL, address.into());
        values.set(CAL_ENDPOINT, address.into());
        values.set(CAL_USER, user.into());
        values.set(CAL_PASS, password.into());
        values.set(CAL_FILE, path.into());
        values.set(CAL_HORIZON, f64::from(calendar.horizon_hours).into());
        values.set(CAL_REFRESH, f64::from(calendar.refresh_minutes).into());
        values.set(CAL_SNOOZE, f64::from(calendar.snooze_hours).into());
        values.set(CAL_SUMMARY, calendar.daily_summary.is_some().into());
        if let Some(summary) = calendar.daily_summary {
            values.set(
                CAL_SUMMARY_AT,
                format_time(summary.hour, summary.minute).into(),
            );
        }
    }

    /// The view changed `key`: keep the address fields in step, write the
    /// config, and ask for a save when it changed.
    pub fn value_changed(&mut self, key: &str) {
        let mirror = match key {
            CAL_URL => Some(CAL_ENDPOINT),
            CAL_ENDPOINT => Some(CAL_URL),
            _ => None,
        };
        if let Some(other) = mirror {
            let text = self.values.text(key).to_owned();
            self.values.set(other, text.into());
        }
        self.write_values();
    }

    /// Write the values into the config.
    pub fn write_values(&mut self) {
        let values = &self.values;
        let whole = |key: &str| values.number(key).round().max(0.0) as u32;
        let mut config = self.config.clone();
        values.text(CLIENT_NAME).clone_into(&mut config.name);
        config.ongoing_renotify_minutes = whole(ONGOING_RENOTIFY);
        config.tray_icon_style = match values.text(TRAY_ICON) {
            "light" => TrayIconStyle::Light,
            "dark" => TrayIconStyle::Dark,
            _ => TrayIconStyle::Auto,
        };
        config.debug_font_metrics = values.flag(DEBUG_METRICS);
        config.rules.enabled = values.flag(RULES_ENABLED);
        config.calendar = values.flag(CAL_ON).then(|| {
            let text = |key: &str| values.text(key).to_owned();
            let source = match values.text(CAL_SOURCE) {
                SOURCE_ICS_FILE => CalendarSource::IcsFile {
                    path: text(CAL_FILE),
                },
                SOURCE_CALDAV => CalendarSource::CalDav {
                    endpoint: text(CAL_ENDPOINT),
                    user: text(CAL_USER),
                    password: text(CAL_PASS),
                },
                _ => CalendarSource::IcsUrl {
                    url: text(CAL_URL),
                    user: text(CAL_USER),
                    password: text(CAL_PASS),
                },
            };
            // A time being typed keeps the last one that parsed.
            let previous = (self.config.calendar.as_ref())
                .and_then(|calendar| calendar.daily_summary)
                .unwrap_or_default();
            let daily_summary = values.flag(CAL_SUMMARY).then(|| {
                parse_time(values.text(CAL_SUMMARY_AT)).map_or(previous, |(hour, minute)| {
                    DailySummarySettings { hour, minute }
                })
            });
            CalendarConfig {
                source,
                horizon_hours: whole(CAL_HORIZON),
                refresh_minutes: whole(CAL_REFRESH),
                snooze_hours: whole(CAL_SNOOZE),
                daily_summary,
            }
        });
        self.replace_config(config);
    }

    fn replace_config(&mut self, config: Config) {
        if serde_json::to_value(&config).ok() != serde_json::to_value(&self.config).ok() {
            self.config = config;
            self.unsaved = true;
            self.revision += 1;
        }
    }

    /// How many times the config changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The config to save, once, after something changed it.
    pub fn take_save(&mut self) -> Option<Config> {
        std::mem::take(&mut self.unsaved).then(|| self.config.clone())
    }

    /// Whether a change waits to be saved.
    #[cfg(test)]
    pub fn has_unsaved(&self) -> bool {
        self.unsaved
    }

    // ── Servers ──────────────────────────────────────────────────────────

    pub fn server(&self, key: u64) -> Option<&ServerItem> {
        self.servers.iter().find(|item| item.key == key)
    }

    pub fn server_mut(&mut self, key: u64) -> Option<&mut ServerItem> {
        self.servers.iter_mut().find(|item| item.key == key)
    }

    /// Add a blank server and open its editor. Returns its key.
    pub fn add_server(&mut self) -> u64 {
        let key = self.take_key();
        let blank = Server {
            url: String::new(),
            secret: String::new(),
            label: String::new(),
        };
        self.servers.push(ServerItem {
            key,
            saved: None,
            draft: blank,
            reconnecting: false,
        });
        self.editing_server = Some(key);
        key
    }

    /// Save `key`'s draft and close its editor. A new address or secret
    /// starts its client again, so it reconnects.
    pub fn server_done(&mut self, key: u64) {
        let Some(item) = self.server_mut(key) else {
            return;
        };
        let reconnects = item
            .saved
            .as_ref()
            .is_none_or(|saved| saved.url != item.draft.url || saved.secret != item.draft.secret);
        if reconnects {
            item.reconnecting = true;
        }
        item.saved = Some(item.draft.clone());
        if self.editing_server == Some(key) {
            self.editing_server = None;
        }
        self.write_servers();
    }

    /// Remove `key`, saved or not.
    pub fn remove_server(&mut self, key: u64) {
        let was_saved = self.server(key).is_some_and(|item| !item.is_new());
        self.servers.retain(|item| item.key != key);
        if self.editing_server == Some(key) {
            self.editing_server = None;
        }
        if was_saved {
            self.write_servers();
        }
    }

    fn write_servers(&mut self) {
        let mut config = self.config.clone();
        config.servers = (self.servers.iter())
            .filter_map(|item| item.saved.clone())
            .collect();
        self.replace_config(config);
    }

    /// The client of the saved `url` reported in: whatever it says now
    /// speaks for the values it was started with.
    pub fn connection_changed(&mut self, url: &str) {
        for item in &mut self.servers {
            if item.saved.as_ref().is_some_and(|saved| saved.url == url) {
                item.reconnecting = false;
            }
        }
    }

    /// What `item`'s row reports: its saved values' client, or why it has
    /// none.
    pub fn server_status(&self, item: &ServerItem) -> Status {
        use SettingStatusTone as Tone;
        let Some(saved) = &item.saved else {
            return Status::new(Tone::Off, "not saved", None);
        };
        if let Some(error) = url_error(&saved.url) {
            return Status::new(Tone::Error, "1 problem", Some(error.to_owned()));
        }
        if item.reconnecting {
            return Status::new(Tone::Waiting, "connecting", Some("reconnecting".to_owned()));
        }
        match self.connections.get(&saved.url) {
            Some(state) if state.connected => {
                let feeds = state.server_calendars.len();
                let detail = (feeds > 0).then(|| count(feeds, "calendar feed"));
                Status::new(Tone::Ok, "connected", detail)
            }
            Some(ConnectionState {
                last_error: Some(error),
                ..
            }) => Status::new(Tone::Error, "down", Some(error.clone())),
            _ => Status::new(Tone::Waiting, "connecting", None),
        }
    }

    /// The editor's Connection line: the client, or that there is none yet.
    pub fn editor_status(&self, item: &ServerItem) -> Status {
        if item.is_new() {
            return Status::new(
                SettingStatusTone::Off,
                "not saved",
                Some("Connects when you press Done.".to_owned()),
            );
        }
        self.server_status(item)
    }

    /// The Test key's outcome for exactly what the editor holds.
    pub fn test_status(&self, item: &ServerItem) -> Option<Status> {
        use SettingStatusTone as Tone;
        let draft = &item.draft;
        let test = self.tests.get(&(draft.url.clone(), draft.secret.clone()))?;
        Some(match test {
            ServerTest::Running => Status::new(Tone::Running, "testing", Some(draft.url.clone())),
            ServerTest::Passed => Status::new(
                Tone::Ok,
                "test ok",
                Some("Reachable · secret accepted".to_owned()),
            ),
            ServerTest::Failed(error) => {
                Status::new(Tone::Error, "test failed", Some(error.clone()))
            }
        })
    }

    /// Whether the Test key can test what `item`'s editor holds.
    pub fn can_test(&self, item: &ServerItem) -> bool {
        let draft = &item.draft;
        url_error(&draft.url).is_none()
            && self.tests.get(&(draft.url.clone(), draft.secret.clone()))
                != Some(&ServerTest::Running)
    }

    /// Start testing `key`'s draft. Returns the (address, secret) to test.
    pub fn start_test(&mut self, key: u64) -> Option<(String, String)> {
        let item = self.server(key)?;
        if !self.can_test(item) {
            return None;
        }
        let tested = (item.draft.url.clone(), item.draft.secret.clone());
        self.tests.insert(tested.clone(), ServerTest::Running);
        Some(tested)
    }

    /// A test of exactly these values finished. Ignored unless this window
    /// started it.
    pub fn test_finished(&mut self, url: &str, secret: &str, outcome: Result<(), String>) -> bool {
        let Some(slot) = self.tests.get_mut(&(url.to_owned(), secret.to_owned())) else {
            return false;
        };
        *slot = match outcome {
            Ok(()) => ServerTest::Passed,
            Err(error) => ServerTest::Failed(error),
        };
        true
    }

    /// The Servers page's badge: how many are down, or have a problem.
    pub fn servers_badge(&self) -> Option<PageBadge> {
        let statuses: Vec<Status> = (self.servers.iter())
            .filter(|item| !item.is_new())
            .map(|item| self.server_status(item))
            .collect();
        let down = statuses
            .iter()
            .filter(|status| status.label == "down")
            .count();
        let problems = (statuses.iter())
            .filter(|status| status.label == "1 problem")
            .count();
        if down > 0 {
            Some(PageBadge::new(
                format!("{down} down"),
                PageBadgeTone::Danger,
            ))
        } else if problems > 0 {
            Some(PageBadge::new(
                count(problems, "problem"),
                PageBadgeTone::Danger,
            ))
        } else {
            None
        }
    }

    /// The calendars the saved servers' clients say their servers push.
    pub fn server_feeds(&self) -> Vec<ServerFeed> {
        let mut feeds = Vec::new();
        for saved in self.servers.iter().filter_map(|item| item.saved.as_ref()) {
            let Some(state) = self.connections.get(&saved.url) else {
                continue;
            };
            let server = if saved.label.is_empty() {
                saved.url.clone()
            } else {
                saved.label.clone()
            };
            for calendar in &state.server_calendars {
                feeds.push(ServerFeed {
                    server: server.clone(),
                    kind: calendar.kind.clone(),
                    label: calendar.label.clone(),
                    fingerprint: calendar.fingerprint.clone(),
                });
            }
        }
        feeds
    }

    // ── Rules ────────────────────────────────────────────────────────────

    pub fn rule_index(&self, key: u64) -> Option<usize> {
        self.rules.iter().position(|item| item.key == key)
    }

    pub fn rule(&self, key: u64) -> Option<&NotificationRule> {
        self.rule_index(key)
            .map(|index| &self.config.rules.rules[index])
    }

    /// Change `key`'s rule; it applies (and saves) as it is typed.
    pub fn edit_rule(&mut self, key: u64, edit: impl FnOnce(&mut NotificationRule)) {
        let Some(index) = self.rule_index(key) else {
            return;
        };
        let mut config = self.config.clone();
        let rule = &mut config.rules.rules[index];
        // The deprecated flag dismisses whatever the action says; fold it
        // into the action so the editor's Action is what applies.
        if std::mem::take(&mut rule.suppress) {
            rule.action = RuleAction::Dismiss;
        }
        edit(rule);
        self.replace_config(config);
    }

    /// Add a blank rule at the end and open its editor. Returns its key.
    pub fn add_rule(&mut self) -> u64 {
        let key = self.take_key();
        self.rules.push(RuleItem { key, new: true });
        let mut config = self.config.clone();
        config.rules.rules.push(NotificationRule::default());
        self.replace_config(config);
        self.editing_rule = Some(key);
        key
    }

    pub fn rule_done(&mut self, key: u64) {
        if let Some(index) = self.rule_index(key) {
            self.rules[index].new = false;
        }
        if self.editing_rule == Some(key) {
            self.editing_rule = None;
        }
    }

    pub fn remove_rule(&mut self, key: u64) {
        let Some(index) = self.rule_index(key) else {
            return;
        };
        self.rules.remove(index);
        let mut config = self.config.clone();
        config.rules.rules.remove(index);
        self.replace_config(config);
        if self.editing_rule == Some(key) {
            self.editing_rule = None;
        }
    }

    /// Move the rule at `from` so it lands at `to`.
    pub fn move_rule(&mut self, from: usize, to: usize) {
        let len = self.rules.len();
        if from >= len || to >= len || from == to {
            return;
        }
        let item = self.rules.remove(from);
        self.rules.insert(to, item);
        let mut config = self.config.clone();
        let rule = config.rules.rules.remove(from);
        config.rules.rules.insert(to, rule);
        self.replace_config(config);
    }

    /// The Rules page's badge: how many rules are skipped for a bad pattern.
    pub fn rules_badge(&self) -> Option<PageBadge> {
        let problems = (self.config.rules.rules.iter())
            .filter(|rule| regex_error(&rule.pattern).is_some())
            .count();
        (problems > 0).then(|| PageBadge::new(count(problems, "problem"), PageBadgeTone::Danger))
    }

    // ── Calendar ─────────────────────────────────────────────────────────

    /// The local calendar's fingerprint, as a server computes it; `None`
    /// while it is off or has no address.
    pub fn calendar_fingerprint(&self) -> Option<String> {
        let calendar = self.config.calendar.as_ref()?;
        match &calendar.source {
            CalendarSource::IcsFile { path } if !path.is_empty() => {
                Some(calendar_fingerprint(KIND_ICS_FILE, path))
            }
            CalendarSource::IcsUrl { url, .. } if !url.is_empty() => {
                Some(calendar_fingerprint(KIND_ICS_URL, &strip_auth(url)))
            }
            CalendarSource::CalDav { endpoint, .. } if !endpoint.is_empty() => {
                Some(calendar_fingerprint(KIND_CALDAV, &strip_auth(endpoint)))
            }
            _ => None,
        }
    }

    /// The warning when a server pushes the same calendar this client
    /// watches, so every reminder arrives twice.
    pub fn duplicate_calendar(&self) -> Option<String> {
        let local = self.calendar_fingerprint()?;
        let feed = (self.server_feeds().into_iter()).find(|feed| feed.fingerprint == local)?;
        Some(format!(
            "{} on the {} server is the same calendar as this source. Every reminder arrives \
             twice.",
            feed.label, feed.server
        ))
    }
}

/// The footer's note: where the settings are saved, home as ~.
pub fn saved_to(path: &Path, home: Option<&Path>) -> String {
    let shown = home
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| format!("~/{}", rest.display()),
        );
    format!("saved to {shown}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RulesConfig;
    use crate::protocol::ServerCalendarInfo;
    use wgpu_gameui::SettingValue;

    /// A text value, failing when the key holds another kind.
    fn text(values: &SettingsValues, key: &str) -> String {
        match values.value(key) {
            Some(SettingValue::Text(text)) => text.clone(),
            other => panic!("{key} is {other:?}"),
        }
    }

    fn server(label: &str, url: &str, secret: &str) -> Server {
        Server {
            label: label.into(),
            url: url.into(),
            secret: secret.into(),
        }
    }

    fn config() -> Config {
        Config {
            name: "laptop".into(),
            servers: vec![
                server("Work", "wss://work/ws", "w"),
                server("Home", "ws://home/ws", "h"),
            ],
            rules: RulesConfig {
                enabled: true,
                rules: vec![
                    NotificationRule {
                        source: "ci".into(),
                        status: "error".into(),
                        sound: "bell-notification".into(),
                        ..NotificationRule::default()
                    },
                    NotificationRule {
                        server: "Work".into(),
                        pattern: "(?i)standup(".into(),
                        action: RuleAction::Dismiss,
                        ..NotificationRule::default()
                    },
                ],
            },
            calendar: Some(CalendarConfig {
                source: CalendarSource::CalDav {
                    endpoint: "https://dav/cal/".into(),
                    user: "bart".into(),
                    password: "pw".into(),
                },
                horizon_hours: 24,
                refresh_minutes: 10,
                snooze_hours: 2,
                daily_summary: Some(DailySummarySettings {
                    hour: 21,
                    minute: 5,
                }),
            }),
            tray_icon_style: TrayIconStyle::Dark,
            ..Config::default()
        }
    }

    fn model() -> Model {
        Model::new(config(), true, HashMap::new())
    }

    fn connected(feeds: &[(&str, &str, &str)]) -> ConnectionState {
        ConnectionState {
            connected: true,
            last_error: None,
            server_calendars: feeds
                .iter()
                .map(|(kind, label, fingerprint)| ServerCalendarInfo {
                    kind: (*kind).into(),
                    label: (*label).into(),
                    fingerprint: (*fingerprint).into(),
                })
                .collect(),
        }
    }

    fn json(config: &Config) -> serde_json::Value {
        serde_json::to_value(config).unwrap()
    }

    #[test]
    fn values_show_the_config() {
        let m = model();
        assert_eq!(text(&m.values, CLIENT_NAME), "laptop");
        assert!(m.values.flag(STARTUP_AUTO));
        assert_eq!(m.values.text(TRAY_ICON), "dark");
        assert!(m.values.flag(CAL_ON));
        assert_eq!(m.values.text(CAL_SOURCE), SOURCE_CALDAV);
        assert_eq!(m.values.text(CAL_ENDPOINT), "https://dav/cal/");
        assert_eq!(m.values.text(CAL_URL), "https://dav/cal/");
        assert_eq!(m.values.text(CAL_USER), "bart");
        assert_eq!(m.values.number(CAL_HORIZON), 24.0);
        assert_eq!(m.values.text(CAL_SUMMARY_AT), "21:05");
        assert!(!m.has_unsaved());
    }

    #[test]
    fn writing_unchanged_values_changes_nothing() {
        let mut m = model();
        let before = json(&m.config);
        m.write_values();
        assert_eq!(json(&m.config), before);
        assert!(m.take_save().is_none());
    }

    #[test]
    fn writing_keeps_what_the_window_does_not_show() {
        let mut original = config();
        original.center_panel.respect_work_area_top = true;
        let mut m = Model::new(original, false, HashMap::new());
        m.values.set(CLIENT_NAME, "desk".into());
        m.value_changed(CLIENT_NAME);
        let saved = m.take_save().expect("a save");
        assert_eq!(saved.name, "desk");
        assert!(saved.center_panel.respect_work_area_top);
        assert!(m.take_save().is_none(), "one save per change");
    }

    #[test]
    fn the_two_address_fields_are_one_value() {
        let mut m = model();
        m.values.set(CAL_URL, "https://other/".into());
        m.value_changed(CAL_URL);
        assert_eq!(m.values.text(CAL_ENDPOINT), "https://other/");
        let Some(CalendarConfig {
            source: CalendarSource::CalDav { endpoint, .. },
            ..
        }) = &m.config.calendar
        else {
            panic!("still CalDAV");
        };
        assert_eq!(endpoint, "https://other/");
    }

    #[test]
    fn switching_the_source_keeps_the_address_and_credentials() {
        let mut m = model();
        m.values.set(CAL_SOURCE, SOURCE_ICS_URL.into());
        m.value_changed(CAL_SOURCE);
        assert_eq!(
            m.config.calendar.as_ref().unwrap().source,
            CalendarSource::IcsUrl {
                url: "https://dav/cal/".into(),
                user: "bart".into(),
                password: "pw".into(),
            }
        );
    }

    #[test]
    fn turning_the_calendar_off_and_on_keeps_its_settings() {
        let mut m = model();
        let before = m.config.calendar.clone();
        m.values.set(CAL_ON, false.into());
        m.value_changed(CAL_ON);
        assert_eq!(m.config.calendar, None);
        m.values.set(CAL_ON, true.into());
        m.value_changed(CAL_ON);
        assert_eq!(m.config.calendar, before);
    }

    #[test]
    fn a_new_calendar_starts_from_the_schema_defaults() {
        let mut m = Model::new(Config::default(), false, HashMap::new());
        m.values.set(CAL_ON, true.into());
        m.value_changed(CAL_ON);
        let calendar = m.config.calendar.expect("on");
        assert_eq!(
            calendar.source,
            CalendarSource::IcsUrl {
                url: String::new(),
                user: String::new(),
                password: String::new(),
            }
        );
        assert_eq!(
            (
                calendar.horizon_hours,
                calendar.refresh_minutes,
                calendar.snooze_hours
            ),
            (48, 5, 4)
        );
        assert_eq!(calendar.daily_summary, None);
    }

    #[test]
    fn a_summary_time_being_typed_keeps_the_last_good_one() {
        let mut m = model();
        m.values.set(CAL_SUMMARY_AT, "7:".into());
        m.value_changed(CAL_SUMMARY_AT);
        assert_eq!(
            m.config.calendar.as_ref().unwrap().daily_summary,
            Some(DailySummarySettings {
                hour: 21,
                minute: 5
            })
        );
        m.values.set(CAL_SUMMARY_AT, "7:30".into());
        m.value_changed(CAL_SUMMARY_AT);
        assert_eq!(
            m.config.calendar.as_ref().unwrap().daily_summary,
            Some(DailySummarySettings {
                hour: 7,
                minute: 30
            })
        );
    }

    #[test]
    fn times_parse_as_24_hour_clock_times() {
        assert_eq!(parse_time("12:00"), Some((12, 0)));
        assert_eq!(parse_time(" 7:05 "), Some((7, 5)));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
        for bad in ["24:00", "12:60", "12", "12:5", ":30", "ab:cd", "123:00", ""] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn numbers_are_whole() {
        let mut m = model();
        m.values.set(ONGOING_RENOTIFY, 12.6.into());
        m.value_changed(ONGOING_RENOTIFY);
        assert_eq!(m.config.ongoing_renotify_minutes, 13);
    }

    #[test]
    fn url_errors_say_what_is_wrong() {
        assert_eq!(url_error(""), Some("Address is empty."));
        assert_eq!(
            url_error("http://x"),
            Some("Address must start with ws:// or wss://.")
        );
        assert_eq!(url_error("ws://x/ws"), None);
        assert_eq!(url_error("wss://x/ws"), None);
    }

    #[test]
    fn regex_errors_give_the_reason_alone() {
        assert_eq!(regex_error(""), None);
        assert_eq!(regex_error("(?i)deploy"), None);
        assert_eq!(
            regex_error("(?i)standup(").as_deref(),
            Some("Not a valid regex: unclosed group")
        );
    }

    #[test]
    fn a_server_edit_is_a_draft_until_done() {
        let mut m = model();
        let key = m.servers[0].key;
        m.editing_server = Some(key);
        m.server_mut(key).unwrap().draft.secret = "new".into();
        assert!(m.server(key).unwrap().is_dirty());
        assert!(!m.has_unsaved(), "a draft is not saved");
        m.server_done(key);
        let saved = m.take_save().expect("Done saves");
        assert_eq!(saved.servers[0].secret, "new");
        assert_eq!(m.editing_server, None);
        let item = m.server(key).unwrap();
        assert!(!item.is_dirty());
        assert!(item.reconnecting, "a new secret reconnects");
    }

    #[test]
    fn a_new_label_saves_without_reconnecting() {
        let mut m = model();
        let key = m.servers[0].key;
        m.server_mut(key).unwrap().draft.label = "Office".into();
        m.server_done(key);
        assert!(!m.server(key).unwrap().reconnecting);
        assert_eq!(m.config.servers[0].label, "Office");
    }

    #[test]
    fn a_new_server_is_saved_by_done_and_dropped_by_remove() {
        let mut m = model();
        let key = m.add_server();
        assert_eq!(m.editing_server, Some(key));
        assert!(m.server(key).unwrap().is_new());
        assert!(!m.has_unsaved(), "a blank server is not saved");
        m.remove_server(key);
        assert!(!m.has_unsaved(), "discarding it saves nothing");

        let key = m.add_server();
        m.server_mut(key).unwrap().draft = server("Ops", "wss://ops/ws", "o");
        m.server_done(key);
        assert_eq!(m.take_save().unwrap().servers.len(), 3);
        assert!(m.server(key).unwrap().reconnecting);
    }

    #[test]
    fn removing_a_saved_server_saves_at_once() {
        let mut m = model();
        let key = m.servers[1].key;
        m.remove_server(key);
        let saved = m.take_save().expect("a save");
        assert_eq!(saved.servers, vec![server("Work", "wss://work/ws", "w")]);
    }

    #[test]
    fn server_rows_report_their_client() {
        let mut m = model();
        let (work, home) = (m.servers[0].clone(), m.servers[1].clone());
        assert_eq!(m.server_status(&work).label, "connecting");
        m.connections.insert(
            "wss://work/ws".into(),
            connected(&[("caldav", "Team", "fp1"), ("icsUrl", "Rota", "fp2")]),
        );
        m.connections.insert(
            "ws://home/ws".into(),
            ConnectionState {
                connected: false,
                last_error: Some("Connection refused".into()),
                server_calendars: Vec::new(),
            },
        );
        let status = m.server_status(&work);
        assert_eq!(status.tone, SettingStatusTone::Ok);
        assert_eq!(status.label, "connected");
        assert_eq!(status.detail.as_deref(), Some("2 calendar feeds"));
        let status = m.server_status(&home);
        assert_eq!(status.tone, SettingStatusTone::Error);
        assert_eq!(status.label, "down");
        assert_eq!(status.detail.as_deref(), Some("Connection refused"));
        assert_eq!(
            m.servers_badge(),
            Some(PageBadge::new("1 down", PageBadgeTone::Danger))
        );
    }

    #[test]
    fn a_reconnecting_server_waits_for_its_new_client() {
        let mut m = model();
        m.connections.insert("wss://work/ws".into(), connected(&[]));
        let key = m.servers[0].key;
        m.server_mut(key).unwrap().draft.secret = "rotated".into();
        m.server_done(key);
        let status = m.server_status(m.server(key).unwrap());
        assert_eq!(
            (status.tone, status.label.as_str(), status.detail.as_deref()),
            (
                SettingStatusTone::Waiting,
                "connecting",
                Some("reconnecting")
            )
        );
        m.connection_changed("wss://work/ws");
        assert_eq!(m.server_status(m.server(key).unwrap()).label, "connected");
    }

    #[test]
    fn a_saved_bad_address_is_a_problem() {
        let mut config = config();
        config.servers[1].url = "http://home".into();
        let m = Model::new(config, false, HashMap::new());
        let status = m.server_status(&m.servers[1]);
        assert_eq!(status.label, "1 problem");
        assert_eq!(
            status.detail.as_deref(),
            Some("Address must start with ws:// or wss://.")
        );
        assert_eq!(
            m.servers_badge(),
            Some(PageBadge::new("1 problem", PageBadgeTone::Danger))
        );
    }

    #[test]
    fn the_editor_of_a_new_server_says_it_is_not_saved() {
        let mut m = model();
        let key = m.add_server();
        let status = m.editor_status(m.server(key).unwrap());
        assert_eq!(status.tone, SettingStatusTone::Off);
        assert_eq!(status.label, "not saved");
        assert_eq!(
            status.detail.as_deref(),
            Some("Connects when you press Done.")
        );
    }

    #[test]
    fn tests_speak_only_for_the_exact_values_tested() {
        let mut m = model();
        let key = m.servers[0].key;
        assert_eq!(m.test_status(&m.servers[0]), None);
        assert_eq!(
            m.start_test(key),
            Some(("wss://work/ws".into(), "w".into()))
        );
        assert_eq!(m.test_status(&m.servers[0]).unwrap().label, "testing");
        assert!(!m.can_test(&m.servers[0]), "one test at a time");
        assert_eq!(m.start_test(key), None);
        assert!(m.test_finished(
            "wss://work/ws",
            "w",
            Err("Server rejected the secret (401).".into())
        ));
        let status = m.test_status(&m.servers[0]).unwrap();
        assert_eq!(status.label, "test failed");
        assert_eq!(
            status.detail.as_deref(),
            Some("Server rejected the secret (401).")
        );

        m.server_mut(key).unwrap().draft.secret = "other".into();
        assert_eq!(m.test_status(m.server(key).unwrap()), None);
        assert!(!m.test_finished("wss://x/ws", "y", Ok(())), "not ours");
    }

    #[test]
    fn a_bad_address_cannot_be_tested() {
        let mut m = model();
        let key = m.add_server();
        assert!(!m.can_test(m.server(key).unwrap()));
        assert_eq!(m.start_test(key), None);
    }

    #[test]
    fn rules_apply_as_they_are_typed() {
        let mut m = model();
        let key = m.rules[0].key;
        m.edit_rule(key, |rule| rule.source = "deploy".into());
        assert_eq!(m.take_save().unwrap().rules.rules[0].source, "deploy");
    }

    #[test]
    fn editing_a_rule_drops_the_deprecated_suppress_flag() {
        let mut config = config();
        config.rules.rules[0].suppress = true;
        let mut m = Model::new(config, false, HashMap::new());
        let key = m.rules[0].key;
        m.edit_rule(key, |rule| rule.source = "deploy".into());
        let rule = &m.config.rules.rules[0];
        assert!(!rule.suppress);
        assert_eq!(rule.action, RuleAction::Dismiss, "still dismisses");
        m.edit_rule(key, |rule| rule.action = RuleAction::Silent);
        assert_eq!(
            m.config.rules.rules[0].effective_action(),
            &RuleAction::Silent
        );
    }

    #[test]
    fn rules_add_move_and_remove_with_their_keys() {
        let mut m = model();
        let (first, second) = (m.rules[0].key, m.rules[1].key);
        let added = m.add_rule();
        assert_eq!(m.editing_rule, Some(added));
        assert!(m.rules[2].new);
        assert_eq!(m.config.rules.rules.len(), 3);
        m.rule_done(added);
        assert!(!m.rules[2].new);
        assert_eq!(m.editing_rule, None);

        m.move_rule(0, 2);
        assert_eq!(
            m.rules.iter().map(|item| item.key).collect::<Vec<_>>(),
            vec![second, added, first]
        );
        assert_eq!(m.rule(first).unwrap().source, "ci");
        m.remove_rule(second);
        assert_eq!(m.config.rules.rules.len(), 2);
        assert_eq!(m.rule(first).unwrap().source, "ci");
    }

    #[test]
    fn a_bad_pattern_is_a_problem_on_the_page() {
        let mut m = model();
        assert_eq!(
            m.rules_badge(),
            Some(PageBadge::new("1 problem", PageBadgeTone::Danger))
        );
        let key = m.rules[1].key;
        m.edit_rule(key, |rule| rule.pattern = "(?i)standup".into());
        assert_eq!(m.rules_badge(), None);
    }

    #[test]
    fn a_server_pushing_this_calendar_is_flagged() {
        let mut m = model();
        assert_eq!(m.duplicate_calendar(), None);
        let local = m.calendar_fingerprint().expect("a CalDAV address");
        m.connections.insert(
            "wss://work/ws".into(),
            connected(&[("caldav", "Team calendar", &local)]),
        );
        assert_eq!(
            m.duplicate_calendar().as_deref(),
            Some(
                "Team calendar on the Work server is the same calendar as this source. Every \
                 reminder arrives twice."
            )
        );
        assert_eq!(m.server_feeds().len(), 1);
        m.values.set(CAL_ON, false.into());
        m.value_changed(CAL_ON);
        assert_eq!(m.duplicate_calendar(), None);
    }

    #[test]
    fn the_footer_shortens_home() {
        assert_eq!(
            saved_to(
                Path::new("/Users/me/Library/cross-notifier/config.json"),
                Some(Path::new("/Users/me"))
            ),
            "saved to ~/Library/cross-notifier/config.json"
        );
        assert_eq!(
            saved_to(Path::new("/etc/config.json"), Some(Path::new("/Users/me"))),
            "saved to /etc/config.json"
        );
    }

    #[test]
    fn sounds_read_as_their_file_names() {
        assert_eq!(sound_label("bell-notification"), "bell-notification");
        assert_eq!(sound_label("/Users/me/ding.wav"), "ding.wav");
    }
}
