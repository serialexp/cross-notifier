//! The settings window's schema: its tabs, pages and the settings the view
//! draws itself. The Servers and Rules lists, the calendar feeds and the
//! duplicate-calendar warning are custom rows (see `pages.rs`).

use wgpu_gameui::{
    Setting, SettingOption, SettingsPage, SettingsSchema, SettingsSection, SettingsTab,
};

pub const CLIENT_NAME: &str = "client.name";
pub const ONGOING_RENOTIFY: &str = "ongoing.renotify";
pub const STARTUP_AUTO: &str = "startup.auto";
pub const TRAY_ICON: &str = "tray.icon";
pub const DEBUG_METRICS: &str = "debug.metrics";
pub const RULES_ENABLED: &str = "rules.enabled";
pub const CAL_ON: &str = "cal.on";
pub const CAL_SOURCE: &str = "cal.source";
/// The ICS URL; shares its value with [`CAL_ENDPOINT`], under its own label.
pub const CAL_URL: &str = "cal.url";
/// The CalDAV endpoint; shares its value with [`CAL_URL`].
pub const CAL_ENDPOINT: &str = "cal.endpoint";
pub const CAL_FILE: &str = "cal.file";
pub const CAL_USER: &str = "cal.user";
pub const CAL_PASS: &str = "cal.pass";
pub const CAL_HORIZON: &str = "cal.horizon";
pub const CAL_REFRESH: &str = "cal.refresh";
pub const CAL_SNOOZE: &str = "cal.snooze";
pub const CAL_SUMMARY: &str = "cal.summary";
pub const CAL_SUMMARY_AT: &str = "cal.summaryAt";

pub const SOURCE_ICS_URL: &str = "icsUrl";
pub const SOURCE_ICS_FILE: &str = "icsFile";
pub const SOURCE_CALDAV: &str = "caldav";

/// The custom rows of each page that has them.
pub const TAG_SERVERS: u32 = 1;
pub const TAG_RULES: u32 = 2;
pub const TAG_CALENDAR: u32 = 3;

pub const PAGE_SERVERS: &str = "servers";
pub const PAGE_RULES: &str = "rules";
pub const PAGE_CALENDAR: &str = "calendar";

/// The largest interval the number fields take: a year, in its unit.
const MAX_MINUTES: f64 = 525_600.0;
const MAX_HOURS: f64 = 8_760.0;

const GENERAL: &[SettingsSection] = &[
    SettingsSection::new(
        "Identity",
        &[Setting::text(CLIENT_NAME, "Name", "")
            .placeholder("this machine")
            .describe(
                "Sent to every server. Shown as \u{201c}Resolved by \u{2026}\u{201d} when this \
                 client handles an exclusive notification.",
            )],
    ),
    SettingsSection::new(
        "Ongoing notifications",
        &[Setting::number(
            ONGOING_RENOTIFY,
            "Re-notify every",
            30.0,
            1.0,
            MAX_MINUTES,
            1.0,
        )
        .unit("min")
        .describe("Repeat deliveries update the center silently until this interval elapses.")],
    ),
    SettingsSection::new(
        "Startup",
        &[Setting::toggle(STARTUP_AUTO, "Start on login", false)
            .describe("LaunchAgent on macOS, systemd user service on Linux.")],
    ),
];

const TRAY_OPTIONS: &[SettingOption] = &[
    SettingOption::new("auto", "Auto"),
    SettingOption::new("light", "Light panel"),
    SettingOption::new("dark", "Dark panel"),
];

const APPEARANCE: &[SettingsSection] = &[SettingsSection::new(
    "Tray",
    &[
        Setting::choice(TRAY_ICON, "Tray icon", "auto", TRAY_OPTIONS).describe(
            "Auto reads the desktop colour scheme. On Plasma, pick a variant if auto-detect gets \
         the panel wrong. macOS inverts the icon itself.",
        ),
    ],
)];

const ADVANCED: &[SettingsSection] = &[SettingsSection::new(
    "Debug",
    &[
        Setting::toggle(DEBUG_METRICS, "Font metrics overlay", false)
            .describe("Draws glyph boxes and baselines over every text block."),
    ],
)];

const RULES: &[SettingsSection] = &[SettingsSection::new(
    "",
    &[Setting::toggle(RULES_ENABLED, "Apply rules", true)
        .describe("Off: every notification shows normally; the list is kept.")
        .keywords(&["filter", "mute", "sound", "regex"])],
)];

const SOURCE_OPTIONS: &[SettingOption] = &[
    SettingOption::new(SOURCE_ICS_URL, "ICS URL"),
    SettingOption::new(SOURCE_ICS_FILE, "ICS File"),
    SettingOption::new(SOURCE_CALDAV, "CalDAV"),
];

const CAL_KEYWORDS: &[&str] = &["ics", "caldav", "agenda", "reminder", "snooze"];

const CALENDAR: &[SettingsSection] = &[
    SettingsSection::new(
        "Source",
        &[
            Setting::toggle(CAL_ON, "Calendar reminders", false)
                .describe("Reminders before events, from a local calendar source.")
                .keywords(CAL_KEYWORDS),
            Setting::choice(CAL_SOURCE, "Source", SOURCE_ICS_URL, SOURCE_OPTIONS),
            Setting::text(CAL_URL, "URL", "")
                .mono()
                .placeholder("https://example.com/cal.ics"),
            Setting::text(CAL_ENDPOINT, "Endpoint", "")
                .mono()
                .placeholder("https://caldav.example.com/dav/\u{2026}/"),
            Setting::file(CAL_FILE, "File", "")
                .placeholder("/path/to/calendar.ics")
                .accept(&["ics"]),
            Setting::text(CAL_USER, "User", ""),
            Setting::text(CAL_PASS, "App password", "").mono(),
        ],
    ),
    SettingsSection::new(
        "Schedule",
        &[
            Setting::number(CAL_HORIZON, "Look ahead", 48.0, 1.0, MAX_HOURS, 1.0).unit("h"),
            Setting::number(CAL_REFRESH, "Refresh every", 5.0, 1.0, MAX_MINUTES, 1.0).unit("min"),
            Setting::number(CAL_SNOOZE, "Snooze length", 4.0, 1.0, MAX_HOURS, 1.0)
                .unit("h")
                .describe("Used by the Snooze key on reminders."),
            Setting::toggle(CAL_SUMMARY, "Daily summary", false)
                .describe("Tomorrow's agenda as one notification."),
            Setting::text(CAL_SUMMARY_AT, "Summary at", "12:00")
                .mono()
                .describe("Local time, 24 h."),
        ],
    ),
];

pub const SCHEMA: SettingsSchema = SettingsSchema::new(&[
    SettingsTab::new(
        "client",
        "Client",
        &[
            SettingsPage::new("general", "General", GENERAL).glyph("gear-six"),
            SettingsPage::new("appearance", "Appearance", APPEARANCE).glyph("paint-brush"),
            SettingsPage::new("advanced", "Advanced", ADVANCED).glyph("wrench"),
        ],
    ),
    SettingsTab::new(
        "sources",
        "Sources",
        &[
            SettingsPage::custom(PAGE_SERVERS, "Servers", TAG_SERVERS).glyph("plugs-connected"),
            SettingsPage::new(PAGE_RULES, "Rules", RULES)
                .custom_rows(TAG_RULES)
                .glyph("funnel"),
            SettingsPage::new(PAGE_CALENDAR, "Calendar", CALENDAR)
                .custom_rows(TAG_CALENDAR)
                .glyph("calendar-dots"),
        ],
    ),
]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_is_valid() {
        SCHEMA.validate().unwrap();
    }
}
