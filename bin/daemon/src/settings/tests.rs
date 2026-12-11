//! Headless frames of the whole settings window: every page, with and
//! without its editors open, laid out without overlaps or clipped text.

use std::collections::HashMap;

use wgpu_gameui::debug::{LintConfig, Severity};
use wgpu_gameui::{DebugReport, HeadlessGpu, Srgb, shared_font_system, write_png};

use super::schema::{PAGE_CALENDAR, PAGE_RULES, PAGE_SERVERS};
use super::*;
use crate::config::{
    CalendarConfig, CalendarSource, DailySummarySettings, NotificationRule, RuleAction,
    RulesConfig, Server, TrayIconStyle,
};
use crate::protocol::ServerCalendarInfo;
use crate::server::ConnectionState;

const PAGES: [&str; 6] = [
    "general",
    "appearance",
    "advanced",
    PAGE_SERVERS,
    PAGE_RULES,
    PAGE_CALENDAR,
];
/// The design's size, and the smallest the window goes.
const SIZES: [[f32; 2]; 2] = [[860.0, 620.0], [560.0, 380.0]];

fn server(label: &str, url: &str) -> Server {
    Server {
        label: label.into(),
        url: url.into(),
        secret: "s".into(),
    }
}

fn config() -> Config {
    Config {
        name: "laptop".into(),
        servers: vec![
            server("Work", "wss://work.example.com/ws"),
            server("Home", "ws://home:9876/ws"),
            server("", "http://not-a-socket"),
        ],
        rules: RulesConfig {
            enabled: true,
            rules: vec![
                NotificationRule {
                    source: "jenkins".into(),
                    status: "error".into(),
                    pattern: "deploy".into(),
                    sound: "bell-notification".into(),
                    ..NotificationRule::default()
                },
                NotificationRule {
                    server: "Work".into(),
                    pattern: "(?i)standup(".into(),
                    action: RuleAction::Dismiss,
                    ..NotificationRule::default()
                },
                NotificationRule {
                    sound: "/Users/someone/sounds/a-rather-long-custom-alert-name.wav".into(),
                    action: RuleAction::Silent,
                    ..NotificationRule::default()
                },
            ],
        },
        calendar: Some(CalendarConfig {
            source: CalendarSource::CalDav {
                endpoint: "https://dav.example.com/cal/".into(),
                user: "someone".into(),
                password: "pw".into(),
            },
            horizon_hours: 24,
            refresh_minutes: 10,
            snooze_hours: 2,
            daily_summary: Some(DailySummarySettings { hour: 9, minute: 0 }),
        }),
        tray_icon_style: TrayIconStyle::Dark,
        ..Config::default()
    }
}

/// Work is connected and shares a calendar (the one configured here too),
/// Home failed.
fn connections() -> HashMap<String, ConnectionState> {
    let mut map = HashMap::new();
    map.insert(
        "wss://work.example.com/ws".into(),
        ConnectionState {
            connected: true,
            last_error: None,
            server_calendars: vec![
                ServerCalendarInfo {
                    kind: "caldav".into(),
                    label: "Team calendar".into(),
                    fingerprint: "abc".into(),
                },
                ServerCalendarInfo {
                    kind: "icsUrl".into(),
                    label: "Holidays".into(),
                    fingerprint: "def".into(),
                },
            ],
        },
    );
    map.insert(
        "ws://home:9876/ws".into(),
        ConnectionState {
            connected: false,
            last_error: Some("Secret rejected by server (401 Unauthorized)".into()),
            server_calendars: Vec::new(),
        },
    );
    map
}

fn view(config: Config, connections: HashMap<String, ConnectionState>) -> View {
    let model = Model::new(config, false, connections);
    View::new(
        model,
        "saved to ~/Library/Application Support/cross-notifier/config.json".into(),
        crate::ui::theme(),
        LayerStack::with_font_system(shared_font_system()),
    )
}

/// Show `page` and settle its layout over a few frames.
fn show(view: &mut View, page: &str, size: [f32; 2]) {
    assert!(view.state.show_page(&SCHEMA, page), "no page {page}");
    for _ in 0..3 {
        view.frame(&strip(0.0, false, true), size, 1.0 / 60.0);
    }
}

fn report(view: &mut View, size: [f32; 2]) -> DebugReport {
    // Rows below the fold are hidden by the page's scroll view; keep every
    // other lint.
    let lints = LintConfig {
        off_screen: false,
        ..LintConfig::default()
    };
    DebugReport::measured_layers(&mut view.layers, Rect::new(0.0, 0.0, size[0], size[1]))
        .with_lints(&lints)
}

fn assert_clean(view: &mut View, page: &str, size: [f32; 2]) {
    show(view, page, size);
    let report = report(view, size);
    if report.problems_at_least(Severity::Error).next().is_some() {
        panic!("{page} at {size:?}:\n{}", report.to_text());
    }
    assert_eq!(
        view.layers.base().dropped_degenerate(),
        0,
        "{page} at {size:?}:\n{}",
        report.to_text()
    );
}

#[test]
fn every_page_is_layout_clean() {
    for size in SIZES {
        for page in PAGES {
            assert_clean(&mut view(config(), connections()), page, size);
        }
    }
}

#[test]
fn every_page_is_layout_clean_with_nothing_set_up() {
    for size in SIZES {
        for page in PAGES {
            assert_clean(&mut view(Config::default(), HashMap::new()), page, size);
        }
    }
}

/// The servers page with Home's editor open after a failed test.
fn editing_server() -> View {
    let mut view = view(config(), connections());
    let model = &mut view.pages.model;
    let key = model.servers[1].key;
    model.editing_server = Some(key);
    let (url, secret) = model.start_test(key).expect("Home can be tested");
    model.test_finished(&url, &secret, Err("Connection refused".into()));
    view
}

/// The rules page with the broken pattern's editor open.
fn editing_rule() -> View {
    let mut view = view(config(), connections());
    let key = view.pages.model.rules[1].key;
    view.pages.model.editing_rule = Some(key);
    view
}

#[test]
fn open_editors_are_layout_clean() {
    for size in SIZES {
        assert_clean(&mut editing_server(), PAGE_SERVERS, size);
        assert_clean(&mut editing_rule(), PAGE_RULES, size);
    }
}

/// Writes a PNG and layout report of every page, and of the open editors,
/// beneath `bin/daemon/target/ui-screenshots/settings`, for comparing with
/// the design.
#[test]
#[ignore = "writes visual-inspection artifacts and needs a wgpu adapter"]
fn settings_screenshots() {
    let Some(mut gpu) = HeadlessGpu::new() else {
        eprintln!("No headless wgpu adapter; skipping settings screenshots");
        return;
    };
    let size = SIZES[0];
    let mut shots: Vec<(String, View)> = PAGES
        .iter()
        .map(|page| (page.to_string(), view(config(), connections())))
        .collect();
    shots.push(("servers-editing".into(), editing_server()));
    shots.push(("rules-editing".into(), editing_rule()));
    let output = std::path::Path::new("target/ui-screenshots/settings");
    for (name, mut view) in shots {
        let page = name.split('-').next().unwrap_or(&name).to_owned();
        show(&mut view, &page, size);
        let report = report(&mut view, size);
        report
            .write_to_dir(output.join(&name))
            .expect("write settings report");
        let pixels = gpu.capture_layers(
            &view.layers,
            (size[0] as u32, size[1] as u32),
            Srgb::new(view.theme.background),
        );
        let path = output.join(format!("{name}.png"));
        write_png(&path, &pixels, (size[0] as u32, size[1] as u32)).expect("write screenshot");
        println!("wrote {}", path.display());
    }
}
