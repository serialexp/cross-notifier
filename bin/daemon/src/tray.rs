// System tray icon with context menu.
// Uses tray-icon and its menu module (muda, re-exported as tray_icon::menu).
//
// The menu follows the redesign's `Tray.dc.html`: connection summary,
// Notifications (n), Clear All, a Do Not Disturb submenu, a Servers submenu
// with a status dot per server, the next calendar reminder, Start at Login,
// Settings… and Quit. The app describes it as a [`TrayModel`] snapshot; the
// tray turns that into menu items, rebuilding the menu only when its shape
// (the server list, whether the reminder line shows) changes.
//
// On macOS and Windows the tray lives on the winit thread. On Linux,
// tray-icon requires a GTK event loop, which winit doesn't run, so the tray
// lives on a dedicated GTK thread fed through a channel.
//
// Theme handling: we ship two variants of each icon (idle and "has
// notifications") — black for light panels, white for dark panels. The
// active variant is picked from the user's manual override (`Auto` /
// `Light` / `Dark`), with `Auto` deferring to `crate::theme::detect()`.
// On macOS the choice always collapses to the black icon plus
// `with_icon_as_template(true)`; the OS inverts it as needed. On Linux
// the GTK handler periodically re-evaluates the variant so manual theme
// switches in the desktop propagate without a daemon restart. While Do Not
// Disturb is on, the icon is drawn dimmed.

use chrono::{DateTime, TimeZone, Utc};
use tracing::info;
use tray_icon::menu::{
    CheckMenuItem, Icon as MenuIcon, IconMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem,
    Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use winit::event_loop::EventLoopProxy;

use crate::app::AppEvent;
use crate::config::TrayIconStyle;
use crate::dnd::DndChoice;
use crate::theme;

// Icon byte arrays are embedded so the binary doesn't need to ship the
// PNGs alongside it. Path is relative to this file: bin/daemon/src/ →
// repo root is three levels up.
const TRAY_LIGHT: &[u8] = include_bytes!("../../../tray@2x.png");
const TRAY_NOTIFICATION_LIGHT: &[u8] = include_bytes!("../../../tray-notification@2x.png");
const TRAY_DARK: &[u8] = include_bytes!("../../../tray-dark@2x.png");
const TRAY_NOTIFICATION_DARK: &[u8] = include_bytes!("../../../tray-notification-dark@2x.png");

/// How opaque the tray icon is while Do Not Disturb is on.
const DIMMED_ALPHA: f32 = 0.4;

const MENU_STATUS: &str = "status";
const MENU_NOTIFICATIONS: &str = "notifications";
const MENU_CLEAR_ALL: &str = "clear-all";
const MENU_DND: &str = "dnd";
const MENU_SERVERS: &str = "servers";
const MENU_RECONNECT_ALL: &str = "reconnect-all";
const MENU_NEXT: &str = "next";
const MENU_AUTOSTART: &str = "autostart";
const MENU_SETTINGS: &str = "settings";
const MENU_QUIT: &str = "quit";
/// A server item's id is this prefix followed by the server's URL.
const SERVER_PREFIX: &str = "server:";

/// Longest reminder summary shown in the "Next:" line before it is cut.
const NEXT_SUMMARY_MAX: usize = 40;

/// Status dots: drawn into a square image whose size macOS maps to 18 pt (so
/// the dot is 8 pt); Windows and Linux scale it to their menu icon size.
const DOT_IMAGE: u32 = 36;
const DOT_DIAMETER: f32 = 16.0;

/// A server's connection state, as the tray shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Connected,
    /// Not connected yet, or retrying after a clean disconnect.
    Connecting,
    /// The last attempt failed.
    Down,
}

impl ServerStatus {
    fn word(self) -> &'static str {
        match self {
            ServerStatus::Connected => "connected",
            ServerStatus::Connecting => "connecting",
            ServerStatus::Down => "down",
        }
    }

    fn dot_color(self) -> [u8; 3] {
        match self {
            ServerStatus::Connected => [0x34, 0xc7, 0x59],
            ServerStatus::Connecting => [0xff, 0xd6, 0x0a],
            ServerStatus::Down => [0xff, 0x45, 0x3a],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayServer {
    pub label: String,
    pub url: String,
    pub status: ServerStatus,
}

/// Everything the tray shows, as one snapshot from the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayModel {
    pub servers: Vec<TrayServer>,
    /// Notifications stored in the center.
    pub notification_count: usize,
    /// The Do Not Disturb choice in effect.
    pub dnd: DndChoice,
    /// The Do Not Disturb item's text (see [`crate::dnd::Dnd::tray_label`]).
    pub dnd_label: String,
    /// The "Next: …" line, when calendar reminders have an upcoming event.
    pub next_reminder: Option<String>,
    /// Start at Login's state; `None` where the platform can't do it.
    pub autostart: Option<bool>,
}

impl TrayModel {
    fn has_notifications(&self) -> bool {
        self.notification_count > 0
    }

    fn dimmed(&self) -> bool {
        self.dnd != DndChoice::Off
    }
}

/// The menu's first line: how many configured servers are connected.
fn status_label(servers: &[TrayServer]) -> String {
    let total = servers.len();
    let connected = servers
        .iter()
        .filter(|s| s.status == ServerStatus::Connected)
        .count();
    match (connected, total) {
        (_, 0) => "Not connected".to_string(),
        (1, 1) => "Connected".to_string(),
        (c, t) if c == t => format!("All {t} connected"),
        (c, 1) => format!("{c} of 1 server connected"),
        (c, t) => format!("{c} of {t} servers connected"),
    }
}

fn notifications_label(count: usize) -> String {
    if count == 0 {
        "Notifications".to_string()
    } else {
        format!("Notifications ({count})")
    }
}

/// A server's item in the Servers submenu: its name, or its URL when it
/// has none, and its state word.
fn server_item_parts(server: &TrayServer) -> (&str, &'static str) {
    let name = if server.label.is_empty() {
        server.url.as_str()
    } else {
        server.label.as_str()
    };
    (name, server.status.word())
}

/// The plain-text title of a server's item. Windows right-aligns whatever
/// follows a tab (the convention for shortcut text). macOS replaces this
/// with a formatted title ([`mac_titles`]). Linux panels receive the menu
/// as plain text over D-Bus, so the state can only follow the name there.
fn server_item_label(server: &TrayServer) -> String {
    let (name, state) = server_item_parts(server);
    if cfg!(windows) {
        format!("{name}\t{state}")
    } else {
        format!("{name} · {state}")
    }
}

/// Formatted titles for the Servers submenu on macOS: the state word in the
/// secondary label colour, right-aligned on a tab stop shared by every row.
#[cfg(target_os = "macos")]
mod mac_titles {
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSAttributedStringNSStringDrawing, NSColor, NSFont, NSFontAttributeName,
        NSForegroundColorAttributeName, NSMenu, NSMutableParagraphStyle,
        NSParagraphStyleAttributeName, NSTextAlignment, NSTextTab,
    };
    use objc2_foundation::{
        NSArray, NSAttributedString, NSDictionary, NSMutableAttributedString, NSRange, NSString,
    };
    use tray_icon::menu::{ContextMenu, Submenu};

    /// Space between the longest name and the longest state word.
    const GAP: f64 = 24.0;

    fn styled(text: &str, font: &NSFont) -> Retained<NSMutableAttributedString> {
        let string = NSMutableAttributedString::from_nsstring(&NSString::from_str(text));
        let range = NSRange::new(0, string.length());
        let font: &AnyObject = font.as_ref();
        // SAFETY: NSFontAttributeName takes an NSFont.
        unsafe { string.addAttribute_value_range(NSFontAttributeName, font, range) };
        string
    }

    fn width(string: &NSAttributedString) -> f64 {
        string.size().width
    }

    /// Title the first `rows.len()` items of `submenu` with `rows`
    /// (name, state). Must run on the main thread, as the menu does.
    pub fn set(submenu: &Submenu, rows: &[(&str, &str)]) {
        // SAFETY: muda returns the submenu's live NSMenu, owned by `submenu`.
        let menu = unsafe { &*(submenu.ns_menu() as *const NSMenu) };
        let font = NSFont::menuFontOfSize(0.0);
        let names = rows.iter().map(|(name, _)| width(&styled(name, &font)));
        let states = rows.iter().map(|(_, state)| width(&styled(state, &font)));
        let stop = names.fold(0.0, f64::max) + GAP + states.fold(0.0, f64::max);

        // SAFETY: an empty options dictionary is valid for any tab.
        let tab = unsafe {
            NSTextTab::initWithTextAlignment_location_options(
                NSTextTab::alloc(),
                NSTextAlignment::Right,
                stop,
                &NSDictionary::new(),
            )
        };
        let paragraph = NSMutableParagraphStyle::new();
        paragraph.setTabStops(Some(&NSArray::from_retained_slice(&[tab])));
        let paragraph: &AnyObject = paragraph.as_ref();
        let secondary = NSColor::secondaryLabelColor();
        let secondary: &AnyObject = secondary.as_ref();

        for (index, (name, state)) in rows.iter().enumerate() {
            let Some(item) = menu.itemAtIndex(index as isize) else {
                return;
            };
            let title = styled(&format!("{name}\t{state}"), &font);
            let all = NSRange::new(0, title.length());
            let state_len = NSString::from_str(state).length();
            let state_range = NSRange::new(all.length - state_len, state_len);
            // SAFETY: each value matches its attribute's expected class.
            unsafe {
                title.addAttribute_value_range(NSParagraphStyleAttributeName, paragraph, all);
                title.addAttribute_value_range(
                    NSForegroundColorAttributeName,
                    secondary,
                    state_range,
                );
            }
            item.setAttributedTitle(Some(&title));
        }
    }
}

/// The "Next:" line for an event called `summary` starting at `start`, with
/// the time in `now`'s time zone. Events after today name their day.
pub fn next_reminder_label<Tz: TimeZone>(
    summary: &str,
    start: DateTime<Utc>,
    now: DateTime<Tz>,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let start = start.with_timezone(&now.timezone());
    let summary = summary.trim();
    let summary = if summary.chars().count() > NEXT_SUMMARY_MAX {
        let cut: String = summary.chars().take(NEXT_SUMMARY_MAX - 1).collect();
        format!("{}…", cut.trim_end())
    } else if summary.is_empty() {
        "Untitled event".to_string()
    } else {
        summary.to_string()
    };
    let days = (start.date_naive() - now.date_naive()).num_days();
    let time = start.format("%H:%M");
    match days {
        ..=0 => format!("Next: {summary} at {time}"),
        1 => format!("Next: {summary} tomorrow at {time}"),
        _ => format!("Next: {summary} {} at {time}", start.format("%a")),
    }
}

fn dnd_id(choice: DndChoice) -> &'static str {
    match choice {
        DndChoice::Off => "dnd:off",
        DndChoice::ForOneHour => "dnd:hour",
        DndChoice::UntilTomorrowMorning => "dnd:morning",
        DndChoice::UntilTurnedOff => "dnd:on",
    }
}

/// The app event a menu item with id `id` sends, if any.
fn menu_event(id: &str) -> Option<AppEvent> {
    if let Some(choice) = DndChoice::ALL.into_iter().find(|c| dnd_id(*c) == id) {
        return Some(AppEvent::SetDnd(choice));
    }
    if let Some(url) = id.strip_prefix(SERVER_PREFIX) {
        return Some(AppEvent::ReconnectServer(url.to_string()));
    }
    Some(match id {
        MENU_NOTIFICATIONS => AppEvent::ToggleCenter,
        MENU_CLEAR_ALL => AppEvent::ClearAll,
        MENU_RECONNECT_ALL => AppEvent::ReconnectAll,
        MENU_AUTOSTART => AppEvent::ToggleAutostart,
        MENU_SETTINGS => AppEvent::OpenSettings,
        MENU_QUIT => AppEvent::Quit,
        _ => return None,
    })
}

/// An antialiased dot of `color`, centred in a transparent square.
fn dot_rgba(color: [u8; 3]) -> Vec<u8> {
    let size = DOT_IMAGE as f32;
    let center = size / 2.0;
    let radius = DOT_DIAMETER / 2.0;
    let mut rgba = Vec::with_capacity((DOT_IMAGE * DOT_IMAGE * 4) as usize);
    for y in 0..DOT_IMAGE {
        for x in 0..DOT_IMAGE {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let coverage = (radius + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            rgba.extend_from_slice(&color);
            rgba.push((coverage * 255.0).round() as u8);
        }
    }
    rgba
}

fn dot_icon(status: ServerStatus) -> MenuIcon {
    MenuIcon::from_rgba(dot_rgba(status.dot_color()), DOT_IMAGE, DOT_IMAGE)
        .expect("status dot is a valid icon")
}

#[cfg(target_os = "macos")]
fn accelerator(
    code: tray_icon::menu::accelerator::Code,
) -> Option<tray_icon::menu::accelerator::Accelerator> {
    use tray_icon::menu::accelerator::{Accelerator, Modifiers};
    Some(Accelerator::new(Some(Modifiers::SUPER), code))
}

/// What decides the menu's items, as opposed to their text and state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuShape {
    /// (label, url) of each server.
    servers: Vec<(String, String)>,
    next_reminder: bool,
    autostart: bool,
}

impl MenuShape {
    fn of(model: &TrayModel) -> Self {
        Self {
            servers: model
                .servers
                .iter()
                .map(|s| (s.label.clone(), s.url.clone()))
                .collect(),
            next_reminder: model.next_reminder.is_some(),
            autostart: model.autostart.is_some(),
        }
    }
}

/// The built menu and the items whose text or state changes.
struct TrayMenu {
    shape: MenuShape,
    menu: Menu,
    status: MenuItem,
    notifications: MenuItem,
    clear_all: MenuItem,
    dnd: Submenu,
    dnd_items: Vec<(DndChoice, CheckMenuItem)>,
    servers: Vec<IconMenuItem>,
    /// The Servers submenu, absent when no servers are configured.
    servers_menu: Option<Submenu>,
    next_reminder: Option<MenuItem>,
    autostart: Option<CheckMenuItem>,
}

impl TrayMenu {
    fn build(model: &TrayModel) -> Self {
        let menu = Menu::new();
        let separator = PredefinedMenuItem::separator;
        // Disabled, so it reads as a status line rather than an action.
        let status = MenuItem::with_id(MENU_STATUS, "", false, None);
        let notifications = MenuItem::with_id(MENU_NOTIFICATIONS, "", true, None);
        let clear_all = MenuItem::with_id(MENU_CLEAR_ALL, "Clear All Notifications", true, None);

        // Check items stand in for radio items (muda has none); `update`
        // keeps exactly one checked.
        let dnd = Submenu::with_id(MENU_DND, "Do Not Disturb", true);
        let dnd_items: Vec<_> = DndChoice::ALL
            .into_iter()
            .map(|choice| {
                let item =
                    CheckMenuItem::with_id(dnd_id(choice), choice.label(), true, false, None);
                dnd.append(&item).expect("append menu item");
                (choice, item)
            })
            .collect();

        menu.append_items(&[
            &status,
            &separator(),
            &notifications,
            &clear_all,
            &dnd,
            &separator(),
        ])
        .expect("append menu items");

        let servers: Vec<_> = model
            .servers
            .iter()
            .map(|server| {
                IconMenuItem::with_id(
                    format!("{SERVER_PREFIX}{}", server.url),
                    "",
                    true,
                    None,
                    None,
                )
            })
            .collect();
        let servers_menu = (!servers.is_empty()).then(|| {
            let submenu = Submenu::with_id(MENU_SERVERS, "Servers", true);
            for item in &servers {
                submenu.append(item).expect("append menu item");
            }
            let reconnect_all = MenuItem::with_id(MENU_RECONNECT_ALL, "Reconnect All", true, None);
            submenu
                .append_items(&[&separator(), &reconnect_all])
                .expect("append menu items");
            menu.append(&submenu).expect("append menu item");
            submenu
        });

        let next_reminder = model.next_reminder.as_ref().map(|_| {
            let item = MenuItem::with_id(MENU_NEXT, "", false, None);
            menu.append(&item).expect("append menu item");
            item
        });

        menu.append(&separator()).expect("append menu item");
        let autostart = model.autostart.map(|_| {
            let item = CheckMenuItem::with_id(MENU_AUTOSTART, "Start at Login", true, false, None);
            menu.append(&item).expect("append menu item");
            item
        });

        #[cfg(target_os = "macos")]
        let (settings_key, quit_key) = {
            use tray_icon::menu::accelerator::Code;
            (accelerator(Code::Comma), accelerator(Code::KeyQ))
        };
        #[cfg(not(target_os = "macos"))]
        let (settings_key, quit_key) = (None, None);
        let settings = MenuItem::with_id(MENU_SETTINGS, "Settings…", true, settings_key);
        let quit = MenuItem::with_id(MENU_QUIT, "Quit cross-notifier", true, quit_key);
        menu.append_items(&[&settings, &separator(), &quit])
            .expect("append menu items");

        let built = Self {
            shape: MenuShape::of(model),
            menu,
            status,
            notifications,
            clear_all,
            dnd,
            dnd_items,
            servers,
            servers_menu,
            next_reminder,
            autostart,
        };
        built.update(model);
        built
    }

    /// Set every item's text and state from `model`, whose shape must match.
    /// Always sets the check marks: muda flips a check item itself when it is
    /// clicked, so a click that doesn't change the model still needs undoing.
    fn update(&self, model: &TrayModel) {
        self.status.set_text(status_label(&model.servers));
        self.notifications
            .set_text(notifications_label(model.notification_count));
        self.clear_all.set_enabled(model.notification_count > 0);
        self.dnd.set_text(&model.dnd_label);
        for (choice, item) in &self.dnd_items {
            item.set_checked(*choice == model.dnd);
        }
        for (item, server) in self.servers.iter().zip(&model.servers) {
            item.set_text(server_item_label(server));
            item.set_icon(Some(dot_icon(server.status)));
        }
        #[cfg(target_os = "macos")]
        if let Some(submenu) = &self.servers_menu {
            let rows: Vec<_> = model.servers.iter().map(server_item_parts).collect();
            mac_titles::set(submenu, &rows);
        }
        if let (Some(item), Some(text)) = (&self.next_reminder, &model.next_reminder) {
            item.set_text(text);
        }
        if let (Some(item), Some(on)) = (&self.autostart, model.autostart) {
            item.set_checked(on);
        }
    }
}

fn load_icon(png_bytes: &[u8], dimmed: bool) -> Icon {
    let mut img = image::load_from_memory(png_bytes)
        .expect("Failed to decode tray icon")
        .into_rgba8();
    if dimmed {
        for pixel in img.pixels_mut() {
            pixel[3] = (f32::from(pixel[3]) * DIMMED_ALPHA).round() as u8;
        }
    }
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).expect("Failed to create tray icon")
}

/// Resolve a manual override + detected theme into a concrete variant.
fn resolve_variant(style: TrayIconStyle) -> theme::Variant {
    match style {
        TrayIconStyle::Auto => theme::detect(),
        TrayIconStyle::Light => theme::Variant::Light,
        TrayIconStyle::Dark => theme::Variant::Dark,
    }
}

/// Pick the right embedded PNG bytes for the given (variant, has_notifications) pair.
fn icon_bytes(variant: theme::Variant, has_notifications: bool) -> &'static [u8] {
    match (variant, has_notifications) {
        (theme::Variant::Light, false) => TRAY_LIGHT,
        (theme::Variant::Light, true) => TRAY_NOTIFICATION_LIGHT,
        (theme::Variant::Dark, false) => TRAY_DARK,
        (theme::Variant::Dark, true) => TRAY_NOTIFICATION_DARK,
    }
}

/// The tray icon and its menu, on whichever thread owns them.
struct Tray {
    icon: TrayIcon,
    menu: TrayMenu,
    style: TrayIconStyle,
    variant: theme::Variant,
    /// The (has notifications, dimmed) pair the icon was last drawn with.
    icon_state: (bool, bool),
}

impl Tray {
    fn new(style: TrayIconStyle, model: &TrayModel) -> Self {
        let variant = resolve_variant(style);
        let icon_state = (model.has_notifications(), model.dimmed());
        let menu = TrayMenu::build(model);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.menu.clone()))
            .with_tooltip("cross-notifier")
            .with_icon(load_icon(icon_bytes(variant, icon_state.0), icon_state.1))
            // macOS template inversion: lets the OS flip the black icon to
            // white when the menu bar is dark. Ignored elsewhere.
            .with_icon_as_template(true)
            // Windows: left-click opens the center, right-click the menu.
            .with_menu_on_left_click(!cfg!(target_os = "windows"))
            .build()
            .expect("Failed to create tray icon");
        info!("System tray initialized (variant={variant:?}, style={style:?})");
        Self {
            icon,
            menu,
            style,
            variant,
            icon_state,
        }
    }

    fn update(&mut self, model: &TrayModel) {
        if MenuShape::of(model) == self.menu.shape {
            self.menu.update(model);
        } else {
            self.menu = TrayMenu::build(model);
            self.icon.set_menu(Some(Box::new(self.menu.menu.clone())));
        }
        let icon_state = (model.has_notifications(), model.dimmed());
        if icon_state != self.icon_state {
            self.icon_state = icon_state;
            self.redraw_icon();
        }
    }

    fn set_style(&mut self, style: TrayIconStyle) {
        if style != self.style {
            self.style = style;
            theme::invalidate_cache();
            self.set_variant(resolve_variant(style));
        }
    }

    /// Re-detect the desktop theme, when the style defers to it.
    #[cfg(target_os = "linux")]
    fn redetect(&mut self) {
        if self.style == TrayIconStyle::Auto {
            self.set_variant(theme::detect());
        }
    }

    fn set_variant(&mut self, variant: theme::Variant) {
        if variant != self.variant {
            self.variant = variant;
            self.redraw_icon();
        }
    }

    fn redraw_icon(&self) {
        let (has_notifications, dimmed) = self.icon_state;
        let icon = load_icon(icon_bytes(self.variant, has_notifications), dimmed);
        if let Err(e) = self.icon.set_icon(Some(icon)) {
            tracing::warn!("Tray set_icon failed: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// macOS / Windows: tray lives on the winit thread
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "linux"))]
mod platform {
    use super::*;
    use std::cell::RefCell;

    pub struct TrayState(RefCell<Tray>);

    impl TrayState {
        pub fn new(style: TrayIconStyle, model: &TrayModel) -> Self {
            Self(RefCell::new(Tray::new(style, model)))
        }

        pub fn update(&self, model: &TrayModel) {
            self.0.borrow_mut().update(model);
        }

        pub fn set_theme_override(&self, style: TrayIconStyle) {
            self.0.borrow_mut().set_style(style);
        }
    }
}

// ---------------------------------------------------------------------------
// Linux: tray lives on a dedicated GTK thread
// ---------------------------------------------------------------------------
#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::sync::{Mutex, mpsc};
    use std::time::{Duration, Instant};

    enum TrayCommand {
        Update(TrayModel),
        ThemeOverride(TrayIconStyle),
    }

    pub struct TrayState {
        tx: Mutex<mpsc::Sender<TrayCommand>>,
    }

    impl TrayState {
        pub fn new(style: TrayIconStyle, model: &TrayModel) -> Self {
            let (tx, rx) = mpsc::channel::<TrayCommand>();
            // std channel to wait for the GTK thread to finish init.
            let (ready_tx, ready_rx) = mpsc::channel();
            let model = model.clone();

            std::thread::Builder::new()
                .name("gtk-tray".into())
                .spawn(move || {
                    gtk::init().expect("Failed to initialize GTK for tray icon");
                    let mut tray = Tray::new(style, &model);
                    let _ = ready_tx.send(());

                    // Re-probe the desktop theme at most this often.
                    // theme::detect() caches internally too; this throttle
                    // keeps us from even asking more than ~1Hz.
                    let mut last_auto_check = Instant::now();
                    const AUTO_RECHECK: Duration = Duration::from_millis(1500);

                    // A *timeout* source (not an idle source): an idle
                    // source returning ControlFlow::Continue is a busy-loop
                    // — GTK re-dispatches it as fast as it can, pinning a
                    // CPU core just to poll an almost-always-empty channel.
                    // Polling at 5Hz keeps command latency imperceptible
                    // while letting the thread sleep between ticks.
                    const POLL_INTERVAL: Duration = Duration::from_millis(200);
                    glib::timeout_add_local(POLL_INTERVAL, move || {
                        // Only the newest model matters; older ones queued
                        // behind it are skipped.
                        let mut latest = None;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                TrayCommand::Update(model) => latest = Some(model),
                                TrayCommand::ThemeOverride(style) => tray.set_style(style),
                            }
                        }
                        if let Some(model) = latest {
                            tray.update(&model);
                        }
                        // Pick up a runtime desktop theme switch within ~1.5s.
                        if last_auto_check.elapsed() >= AUTO_RECHECK {
                            last_auto_check = Instant::now();
                            tray.redetect();
                        }
                        glib::ControlFlow::Continue
                    });

                    gtk::main();
                })
                .expect("Failed to spawn GTK tray thread");

            ready_rx
                .recv()
                .expect("GTK tray thread failed to initialize");

            Self { tx: Mutex::new(tx) }
        }

        pub fn update(&self, model: &TrayModel) {
            let _ = self
                .tx
                .lock()
                .unwrap()
                .send(TrayCommand::Update(model.clone()));
        }

        pub fn set_theme_override(&self, style: TrayIconStyle) {
            let _ = self
                .tx
                .lock()
                .unwrap()
                .send(TrayCommand::ThemeOverride(style));
        }
    }
}

pub use platform::TrayState;

/// Set up the global menu (and, on Windows, tray click) handlers that turn
/// tray input into `AppEvent`s. Must be called before the event loop starts.
pub fn setup_event_handlers(proxy: &EventLoopProxy<AppEvent>) {
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if let Some(app_event) = menu_event(event.id.0.as_str()) {
            let _ = menu_proxy.send_event(app_event);
        }
    }));

    #[cfg(target_os = "windows")]
    {
        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
        let click_proxy = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = click_proxy.send_event(AppEvent::ToggleCenter);
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn server(label: &str, status: ServerStatus) -> TrayServer {
        TrayServer {
            label: label.to_string(),
            url: format!("ws://{label}/ws"),
            status,
        }
    }

    #[test]
    fn status_label_summarises_the_servers() {
        use ServerStatus::*;
        assert_eq!(status_label(&[]), "Not connected");
        assert_eq!(status_label(&[server("a", Connected)]), "Connected");
        assert_eq!(
            status_label(&[server("a", Down)]),
            "0 of 1 server connected"
        );
        let three = [
            server("a", Connected),
            server("b", Connected),
            server("c", Connecting),
        ];
        assert_eq!(status_label(&three), "2 of 3 servers connected");
        let healthy = [
            server("a", Connected),
            server("b", Connected),
            server("c", Connected),
        ];
        assert_eq!(status_label(&healthy), "All 3 connected");
    }

    #[test]
    fn notifications_label_drops_the_count_at_zero() {
        assert_eq!(notifications_label(0), "Notifications");
        assert_eq!(notifications_label(5), "Notifications (5)");
    }

    #[test]
    fn server_items_name_the_server_and_its_state() {
        assert_eq!(
            server_item_parts(&server("Work", ServerStatus::Connected)),
            ("Work", "connected")
        );
        assert_eq!(
            server_item_parts(&server("Home NAS", ServerStatus::Down)),
            ("Home NAS", "down")
        );
        let unnamed = TrayServer {
            label: String::new(),
            url: "ws://ops:9876/ws".to_string(),
            status: ServerStatus::Connecting,
        };
        assert_eq!(
            server_item_parts(&unnamed),
            ("ws://ops:9876/ws", "connecting")
        );
    }

    #[test]
    fn server_labels_tab_to_the_state_on_windows_only() {
        let label = server_item_label(&server("Work", ServerStatus::Connected));
        let expected = if cfg!(windows) {
            "Work\tconnected"
        } else {
            "Work · connected"
        };
        assert_eq!(label, expected);
    }

    #[test]
    fn next_reminder_names_the_day_when_it_is_not_today() {
        let tz = FixedOffset::east_opt(9 * 3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap();
        let start = |d, h| {
            tz.with_ymd_and_hms(2026, 12, d, h, 0, 0)
                .unwrap()
                .with_timezone(&Utc)
        };
        assert_eq!(
            next_reminder_label("Design review", start(10, 15), now),
            "Next: Design review at 15:00"
        );
        assert_eq!(
            next_reminder_label("Standup", start(11, 9), now),
            "Next: Standup tomorrow at 09:00"
        );
        // 2026-12-12 is a Saturday.
        assert_eq!(
            next_reminder_label("Retro", start(12, 10), now),
            "Next: Retro Sat at 10:00"
        );
    }

    #[test]
    fn next_reminder_cuts_a_long_summary() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();
        let label = next_reminder_label(&"x".repeat(60), start, now);
        assert_eq!(label, format!("Next: {}… at 15:00", "x".repeat(39)));
        assert_eq!(
            next_reminder_label("  ", start, now),
            "Next: Untitled event at 15:00"
        );
    }

    #[test]
    fn menu_ids_map_to_app_events() {
        let event = |id| format!("{:?}", menu_event(id));
        assert_eq!(event("notifications"), "Some(ToggleCenter)");
        assert_eq!(event("clear-all"), "Some(ClearAll)");
        assert_eq!(event("dnd:hour"), "Some(SetDnd(ForOneHour))");
        assert_eq!(event("dnd:off"), "Some(SetDnd(Off))");
        assert_eq!(
            event("server:ws://a/ws"),
            "Some(ReconnectServer(ws://a/ws))"
        );
        assert_eq!(event("reconnect-all"), "Some(ReconnectAll)");
        assert_eq!(event("autostart"), "Some(ToggleAutostart)");
        assert_eq!(event("settings"), "Some(OpenSettings)");
        assert_eq!(event("quit"), "Some(Quit)");
        assert_eq!(event("status"), "None");
        for choice in DndChoice::ALL {
            assert_eq!(event(dnd_id(choice)), format!("Some(SetDnd({choice:?}))"));
        }
    }

    #[test]
    fn the_status_dot_is_a_filled_circle() {
        let rgba = dot_rgba([1, 2, 3]);
        let alpha = |x: u32, y: u32| rgba[((y * DOT_IMAGE + x) * 4 + 3) as usize];
        let mid = DOT_IMAGE / 2;
        assert_eq!(alpha(mid, mid), 255);
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(mid, mid - DOT_DIAMETER as u32 / 2 - 2), 0);
        assert_eq!(&rgba[0..3], &[1, 2, 3]);
    }

    #[test]
    fn the_menu_shape_ignores_text_and_state() {
        let model = TrayModel {
            servers: vec![server("a", ServerStatus::Connected)],
            notification_count: 3,
            dnd: DndChoice::Off,
            dnd_label: "Do Not Disturb".to_string(),
            next_reminder: None,
            autostart: Some(true),
        };
        let mut changed = model.clone();
        changed.servers[0].status = ServerStatus::Down;
        changed.notification_count = 0;
        changed.dnd = DndChoice::UntilTurnedOff;
        changed.autostart = Some(false);
        assert_eq!(MenuShape::of(&model), MenuShape::of(&changed));
        changed.next_reminder = Some("Next: x at 10:00".to_string());
        assert_ne!(MenuShape::of(&model), MenuShape::of(&changed));
        let mut renamed = model.clone();
        renamed.servers[0].label = "b".to_string();
        assert_ne!(MenuShape::of(&model), MenuShape::of(&renamed));
    }
}
