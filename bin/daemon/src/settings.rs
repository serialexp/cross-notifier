// Settings window rendered with the shared wgpu-gameui immediate-mode UI.
//
// Unlike the popup/center windows (which build a single `DrawList`), the
// settings form uses a `LayerStack` so dropdown option lists can float in a
// popup layer above the scrolled content. It owns its own `UiState` (focus /
// scroll / dropdown / text-edit state), `InputState` (fed from winit events in
// `main.rs`), and the shared Forge `Theme`; the GPU renderer + glyph/image atlas are
// shared via the app's `UiHost`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowAttributes};

use wgpu_gameui::layout::{CrossAlign, HStack, LayoutNode, NodeId, Rect, StackChild};
use wgpu_gameui::{
    ClickTracker, DragTracker, FocusId, InputState, LayerStack, ManualNav, RenderStats,
    StyleResolver, Theme, UiContext, UiState,
};

use crate::app::AppEvent;
use crate::autostart;
use crate::config::{
    CenterPanelConfig, Config, NotificationRule, RuleAction, RulesConfig, Server, TrayIconStyle,
};
use crate::gpu::{GpuContext, WindowSurface};
use crate::server::{ConnectionMap, ConnectionState};
use crate::sound;
use crate::ui::UiHost;
use cross_notifier_calendar::{
    KIND_CALDAV, KIND_ICS_FILE, KIND_ICS_URL, fingerprint as calendar_fingerprint, strip_auth,
};

// ── Dropdown option lists ──────────────────────────────────────────────

const STATUS_OPTIONS: &[&str] = &["Any Status", "info", "success", "warning", "error"];
const ACTION_OPTIONS: &[&str] = &["Normal", "Silent", "Dismiss"];
const TRAY_OPTIONS: &[&str] = &["Auto", "For light panel", "For dark panel"];

fn sound_options() -> Vec<String> {
    let mut opts = vec!["No Sound".to_string()];
    opts.extend(sound::builtin_sounds().iter().map(|s| s.to_string()));
    opts
}

// ── Widget id namespaces ───────────────────────────────────────────────
//
// gameui keys text-edit state by a `FocusId` and open-dropdown state by a
// `DropdownId` (both `u64`). Text inputs need ids that are STABLE across frames
// for a given field so the cursor/selection survive; the per-list entries fold
// the row index into a base so each stays distinct. The two id spaces are
// independent maps, so overlap between focus ids and dropdown ids is harmless —
// but we keep them in separate ranges for clarity.

const ID_NAME: FocusId = 1;
const ID_SRV_LABEL: FocusId = 1_000; // + row
const ID_SRV_URL: FocusId = 2_000; // + row
const ID_SRV_SECRET: FocusId = 3_000; // + row
const ID_RULE_SOURCE: FocusId = 4_000; // + row
const ID_RULE_PATTERN: FocusId = 5_000; // + row
const ID_CAL_ENDPOINT: FocusId = 6_000;
const ID_CAL_USER: FocusId = 6_001;
const ID_CAL_PASSWORD: FocusId = 6_002;
const ID_CAL_PATH: FocusId = 6_003;
const ID_CAL_HORIZON: FocusId = 6_010;
const ID_CAL_REFRESH: FocusId = 6_011;
const ID_CAL_SNOOZE: FocusId = 6_012;
const ID_ONGOING_RENOTIFY: FocusId = 7_001;
const ID_CAL_SUM_HOUR: FocusId = 6_013;
const ID_CAL_SUM_MIN: FocusId = 6_014;

const DD_TRAY: u64 = 1;
const DD_SERVER_BASE: u64 = 10_000; // + rule row
const DD_STATUS_BASE: u64 = 20_000; // + rule row
const DD_SOUND_BASE: u64 = 30_000; // + rule row
const DD_ACTION_BASE: u64 = 40_000; // + rule row

// ── Colors ─────────────────────────────────────────────────────────────

const C_TEXT: [f32; 4] = [0.90, 0.90, 0.95, 1.0];
const C_DIM: [f32; 4] = [0.70, 0.70, 0.80, 1.0];
const C_WARN: [f32; 4] = [0.86, 0.70, 0.24, 1.0];
const C_ERR: [f32; 4] = [0.86, 0.31, 0.31, 1.0];
const C_OK: [f32; 4] = [0.20, 0.80, 0.30, 1.0];
const C_GRAY: [f32; 4] = [0.50, 0.50, 0.50, 1.0];

/// Index in the sound_options list that represents "Custom File..."
fn custom_sound_idx() -> usize {
    sound_options().len()
}

// ── Editable form state ────────────────────────────────────────────────

struct ServerEntry {
    label: String,
    url: String,
    secret: String,
    /// The (url, secret) the running client for this row was started with,
    /// i.e. the saved values. `None` for rows added since the window opened.
    /// `connected` / `last_error` describe that client, so they only apply
    /// while the form still holds these values.
    live: Option<(String, String)>,
    connected: bool,
    /// Most recent connection error (when disconnected). Shown inline.
    last_error: Option<String>,
}

impl ServerEntry {
    fn blank() -> Self {
        Self {
            label: String::new(),
            url: String::new(),
            secret: String::new(),
            live: None,
            connected: false,
            last_error: None,
        }
    }

    /// The values currently in the form, as a test-result key.
    fn form_key(&self) -> (String, String) {
        (self.url.clone(), self.secret.clone())
    }

    /// True while the form holds the values the running client uses.
    fn is_live(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|(url, secret)| *url == self.url && *secret == self.secret)
    }
}

/// Outcome of the Test button for one exact (url, secret) pair.
#[derive(Clone, Debug, PartialEq)]
enum ServerTest {
    Running,
    Passed,
    Failed(String),
}

/// What a server row shows, always describing the values in the form.
#[derive(Clone, Debug, PartialEq)]
enum RowStatus {
    /// Form holds the saved values; their running client is connected.
    Connected,
    /// Form holds the saved values; their running client is not connected.
    Disconnected(Option<String>),
    Testing,
    TestPassed,
    TestFailed(String),
    /// Edited (or new) values nobody has tested yet.
    Untested,
}

/// A test of exactly the form's values wins, because it is the user's latest
/// explicit check. Otherwise the running client speaks for the row, but
/// only while the form still holds the values it was started with.
fn row_status(entry: &ServerEntry, tests: &HashMap<(String, String), ServerTest>) -> RowStatus {
    if let Some(test) = tests.get(&entry.form_key()) {
        return match test {
            ServerTest::Running => RowStatus::Testing,
            ServerTest::Passed => RowStatus::TestPassed,
            ServerTest::Failed(e) => RowStatus::TestFailed(e.clone()),
        };
    }
    if entry.is_live() {
        if entry.connected {
            RowStatus::Connected
        } else {
            RowStatus::Disconnected(entry.last_error.clone())
        }
    } else {
        RowStatus::Untested
    }
}

struct RuleEntry {
    server_idx: usize, // 0 = "Any Server"
    source: String,
    status_idx: usize, // 0 = "Any Status"
    pattern: String,
    sound_idx: usize,     // 0 = "No Sound", 1..N = builtins, N+1 = custom file
    custom_sound: String, // file path when sound_idx == custom marker
    action_idx: usize,    // 0 = Normal, 1 = Silent, 2 = Dismiss
}

#[derive(Default)]
struct SettingsState {
    name: String,
    servers: Vec<ServerEntry>,
    rules_enabled: bool,
    rules: Vec<RuleEntry>,
    autostart_enabled: bool,
    debug_font_metrics: bool,
    tray_icon_style: TrayIconStyle,
    ongoing_renotify_minutes: u32,
    /// Calendar settings surfaced in the UI. `None` means the feature is
    /// off; populated means the user has chosen a source kind.
    calendar: Option<CalendarEntry>,
    /// Calendars advertised by currently-connected servers, flattened
    /// across all servers. Refreshed alongside connection status; empty
    /// when no server is pushing reminders. Display-only.
    server_feeds: Vec<ServerCalendarFeed>,
    /// Test button outcomes, keyed by the exact (url, secret) tested so a
    /// result never describes values the form no longer holds.
    server_tests: HashMap<(String, String), ServerTest>,
}

/// One advertised calendar feed, attributed to the server it came from
/// so the UI can show "Server X is pushing calendar Y".
#[derive(Clone)]
struct ServerCalendarFeed {
    server_label: String,
    kind: String,
    label: String,
    fingerprint: String,
}

/// UI-facing shape for CalendarConfig. Flattens the CalendarSource enum
/// into a `kind` string + all possible fields so the form can render/edit
/// them in place without a type switch each frame.
#[derive(Clone)]
struct CalendarEntry {
    /// "caldav" | "icsUrl" | "icsFile"
    kind: String,
    endpoint: String, // caldav + icsUrl share this (URL field)
    user: String,
    password: String,
    path: String, // icsFile
    horizon_hours: u32,
    refresh_minutes: u32,
    snooze_hours: u32,
    /// Daily summary enabled? When true, `summary_hour`/`summary_minute`
    /// apply; when false they're still editable but ignored on save.
    summary_enabled: bool,
    summary_hour: u32,
    summary_minute: u32,
}

impl Default for CalendarEntry {
    fn default() -> Self {
        Self {
            kind: "caldav".into(),
            endpoint: String::new(),
            user: String::new(),
            password: String::new(),
            path: String::new(),
            horizon_hours: 48,
            refresh_minutes: 5,
            snooze_hours: 4,
            summary_enabled: false,
            summary_hour: 12,
            summary_minute: 0,
        }
    }
}

impl CalendarEntry {
    fn from_config(c: &crate::config::CalendarConfig) -> Self {
        let mut e = CalendarEntry {
            horizon_hours: c.horizon_hours,
            refresh_minutes: c.refresh_minutes,
            snooze_hours: c.snooze_hours,
            summary_enabled: c.daily_summary.is_some(),
            summary_hour: c.daily_summary.map(|s| s.hour).unwrap_or(12),
            summary_minute: c.daily_summary.map(|s| s.minute).unwrap_or(0),
            ..Default::default()
        };
        match &c.source {
            crate::config::CalendarSource::CalDav {
                endpoint,
                user,
                password,
            } => {
                e.kind = "caldav".into();
                e.endpoint = endpoint.clone();
                e.user = user.clone();
                e.password = password.clone();
            }
            crate::config::CalendarSource::IcsUrl {
                url,
                user,
                password,
            } => {
                e.kind = "icsUrl".into();
                e.endpoint = url.clone();
                e.user = user.clone();
                e.password = password.clone();
            }
            crate::config::CalendarSource::IcsFile { path } => {
                e.kind = "icsFile".into();
                e.path = path.clone();
            }
        }
        e
    }

    /// Compute the same fingerprint the server uses, so the UI can flag
    /// "you and the server are pointed at the same calendar". Returns
    /// `None` when the entry is incomplete (e.g. empty URL/path) — no
    /// point comparing to a placeholder.
    fn fingerprint(&self) -> Option<String> {
        match self.kind.as_str() {
            "icsFile" => {
                if self.path.is_empty() {
                    return None;
                }
                Some(calendar_fingerprint(KIND_ICS_FILE, &self.path))
            }
            "icsUrl" => {
                if self.endpoint.is_empty() {
                    return None;
                }
                Some(calendar_fingerprint(
                    KIND_ICS_URL,
                    &strip_auth(&self.endpoint),
                ))
            }
            // CalDAV (and any unrecognised kind that the to_config()
            // fallback would treat as CalDAV).
            _ => {
                if self.endpoint.is_empty() {
                    return None;
                }
                Some(calendar_fingerprint(
                    KIND_CALDAV,
                    &strip_auth(&self.endpoint),
                ))
            }
        }
    }

    fn to_config(&self) -> crate::config::CalendarConfig {
        let source = match self.kind.as_str() {
            "icsUrl" => crate::config::CalendarSource::IcsUrl {
                url: self.endpoint.clone(),
                user: self.user.clone(),
                password: self.password.clone(),
            },
            "icsFile" => crate::config::CalendarSource::IcsFile {
                path: self.path.clone(),
            },
            // caldav and any unknown kind fall through to CalDAV — safest
            // default since it's the most common source.
            _ => crate::config::CalendarSource::CalDav {
                endpoint: self.endpoint.clone(),
                user: self.user.clone(),
                password: self.password.clone(),
            },
        };
        crate::config::CalendarConfig {
            source,
            horizon_hours: self.horizon_hours,
            refresh_minutes: self.refresh_minutes,
            snooze_hours: self.snooze_hours,
            daily_summary: if self.summary_enabled {
                Some(crate::config::DailySummarySettings {
                    hour: self.summary_hour.min(23),
                    minute: self.summary_minute.min(59),
                })
            } else {
                None
            },
        }
    }
}

impl SettingsState {
    fn from_config(config: &Config, connection_status: &HashMap<String, ConnectionState>) -> Self {
        let servers: Vec<ServerEntry> = config
            .servers
            .iter()
            .map(|s| {
                let st = connection_status.get(&s.url);
                ServerEntry {
                    label: s.label.clone(),
                    url: s.url.clone(),
                    secret: s.secret.clone(),
                    live: Some((s.url.clone(), s.secret.clone())),
                    connected: st.map(|s| s.connected).unwrap_or(false),
                    last_error: st.and_then(|s| s.last_error.clone()),
                }
            })
            .collect();

        let sound_opts = sound_options();

        let rules: Vec<RuleEntry> = config
            .rules
            .rules
            .iter()
            .map(|r| {
                // Map server name to index (0 = Any)
                let server_idx = if r.server.is_empty() {
                    0
                } else {
                    servers
                        .iter()
                        .position(|s| s.label == r.server)
                        .map(|i| i + 1)
                        .unwrap_or(0)
                };

                let status_idx = STATUS_OPTIONS
                    .iter()
                    .position(|s| *s == r.status)
                    .unwrap_or(0);

                let (sound_idx, custom_sound) = if r.sound.is_empty() {
                    (0, String::new())
                } else if let Some(idx) = sound_opts.iter().position(|s| s == &r.sound) {
                    (idx, String::new())
                } else {
                    // Not a builtin — treat as custom file path
                    (custom_sound_idx(), r.sound.clone())
                };

                let action_idx = match r.effective_action() {
                    RuleAction::Normal => 0,
                    RuleAction::Silent => 1,
                    RuleAction::Dismiss => 2,
                };

                RuleEntry {
                    server_idx,
                    source: r.source.clone(),
                    status_idx,
                    pattern: r.pattern.clone(),
                    sound_idx,
                    custom_sound,
                    action_idx,
                }
            })
            .collect();

        let server_feeds = collect_server_feeds(&config.servers, connection_status);

        Self {
            name: config.name.clone(),
            servers,
            rules_enabled: config.rules.enabled,
            rules,
            autostart_enabled: autostart::is_autostart_installed(),
            debug_font_metrics: config.debug_font_metrics,
            tray_icon_style: config.tray_icon_style,
            ongoing_renotify_minutes: config.ongoing_renotify_minutes,
            calendar: config.calendar.as_ref().map(CalendarEntry::from_config),
            server_feeds,
            server_tests: HashMap::new(),
        }
    }

    fn to_config(&self) -> Config {
        let servers: Vec<Server> = self
            .servers
            .iter()
            .filter(|s| !s.url.is_empty()) // Skip empty entries
            .map(|s| Server {
                label: s.label.clone(),
                url: s.url.clone(),
                secret: s.secret.clone(),
            })
            .collect();

        let sound_opts = sound_options();

        let rules: Vec<NotificationRule> = self
            .rules
            .iter()
            .map(|r| {
                let server = if r.server_idx == 0 {
                    String::new()
                } else {
                    self.servers
                        .get(r.server_idx - 1)
                        .map(|s| s.label.clone())
                        .unwrap_or_default()
                };

                let status = if r.status_idx == 0 {
                    String::new()
                } else {
                    STATUS_OPTIONS.get(r.status_idx).unwrap_or(&"").to_string()
                };

                let sound = if r.sound_idx == custom_sound_idx() {
                    r.custom_sound.clone()
                } else {
                    let sound_name = sound_opts.get(r.sound_idx).cloned().unwrap_or_default();
                    if sound_name == "No Sound" {
                        String::new()
                    } else {
                        sound_name
                    }
                };

                let action = match r.action_idx {
                    1 => RuleAction::Silent,
                    2 => RuleAction::Dismiss,
                    _ => RuleAction::Normal,
                };

                NotificationRule {
                    server,
                    source: r.source.clone(),
                    status,
                    pattern: r.pattern.clone(),
                    sound,
                    action,
                    suppress: false,
                }
            })
            .collect();

        Config {
            name: self.name.clone(),
            servers,
            rules: RulesConfig {
                enabled: self.rules_enabled,
                rules,
            },
            center_panel: CenterPanelConfig::default(),
            ongoing_renotify_minutes: self.ongoing_renotify_minutes,
            calendar: self.calendar.as_ref().map(CalendarEntry::to_config),
            debug_font_metrics: self.debug_font_metrics,
            tray_icon_style: self.tray_icon_style,
        }
    }
}

// ── Settings result ────────────────────────────────────────────────────

pub enum SettingsResult {
    Save(Config),
    Cancel,
}

// ── Settings window ────────────────────────────────────────────────────

pub struct SettingsWindow {
    pub window: Arc<Window>,
    pub surface: WindowSurface,
    state: SettingsState,
    /// gameui per-frame widget state (focus ring, scroll offset, open dropdown,
    /// text-edit cursors). Persistent across frames.
    ui_state: UiState,
    /// Reused across frames (`.clear()` each frame) so gameui's text-measure /
    /// shaped-glyph caches stay warm and the "fresh stack every frame" warning
    /// stays quiet.
    layers: LayerStack,
    /// Accumulated winit input for the current frame, fed by `on_window_event`.
    input: InputState,
    theme: Theme,
    /// Cross-frame drag/click classification feeding `input`.
    drag: DragTracker,
    clicks: ClickTracker,
    start: Instant,
    /// Content height measured last frame, used to size the scrollbar this
    /// frame (a one-frame lag is imperceptible and avoids a measure pass).
    last_content_height: f32,
    /// Last renderer counters, available to developer diagnostics and captures.
    render_stats: Option<RenderStats>,
    result: Option<SettingsResult>,
    connections: ConnectionMap,
    event_proxy: EventLoopProxy<AppEvent>,
    /// Deferred sound to play after the frame (set by a rule's ▶ button).
    pending_play_sound: Option<String>,
}

impl SettingsWindow {
    pub fn new(
        event_loop: &ActiveEventLoop,
        gpu: &GpuContext,
        host: &UiHost,
        config: &Config,
        connection_status: &HashMap<String, ConnectionState>,
        connections: ConnectionMap,
        event_proxy: EventLoopProxy<AppEvent>,
    ) -> Self {
        let attrs = WindowAttributes::default()
            .with_title("Cross-Notifier Settings")
            .with_inner_size(LogicalSize::new(700u32, 700u32))
            .with_decorations(true)
            .with_resizable(true);

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create settings window"),
        );

        let surface = gpu
            .create_surface(window.clone())
            .expect("Failed to create settings surface");

        let state = SettingsState::from_config(config, connection_status);
        let mut ui_state = UiState::new();
        let clipboard = std::rc::Rc::new(std::cell::RefCell::new(arboard::Clipboard::new().ok()));
        ui_state.set_clipboard(
            {
                let clipboard = clipboard.clone();
                move || {
                    clipboard
                        .borrow_mut()
                        .as_mut()
                        .and_then(|clipboard| clipboard.get_text().ok())
                        .unwrap_or_default()
                }
            },
            move |text| {
                if let Some(clipboard) = clipboard.borrow_mut().as_mut() {
                    let _ = clipboard.set_text(text);
                }
            },
        );

        Self {
            window,
            surface,
            state,
            ui_state,
            layers: LayerStack::with_font_system(host.font_system.clone()),
            input: InputState::default(),
            theme: (*host.theme).clone(),
            drag: DragTracker::new(),
            clicks: ClickTracker::new(),
            start: Instant::now(),
            last_content_height: 2000.0,
            render_stats: None,
            result: None,
            connections,
            event_proxy,
            pending_play_sound: None,
        }
    }

    /// Refresh connection status flags from the live connection map.
    /// Non-blocking: if the lock is contended (unlikely), we keep previous values
    /// and pick them up next frame.
    fn sync_connection_status(&mut self) {
        if let Ok(map) = self.connections.try_read() {
            for entry in &mut self.state.servers {
                let live_url = entry.live.as_ref().map(|(url, _)| url);
                match live_url.and_then(|url| map.get(url)) {
                    Some(st) => {
                        entry.connected = st.connected;
                        entry.last_error = st.last_error.clone();
                    }
                    None => {
                        entry.connected = false;
                        entry.last_error = None;
                    }
                }
            }
            // Rebuild server_feeds from the same snapshot so the calendar
            // section reflects the latest advertisement.
            self.state.server_feeds.clear();
            for entry in &self.state.servers {
                let live_url = entry.live.as_ref().map(|(url, _)| url);
                if let Some(st) = live_url.and_then(|url| map.get(url)) {
                    let server_label = if entry.label.is_empty() {
                        entry.url.clone()
                    } else {
                        entry.label.clone()
                    };
                    for c in &st.server_calendars {
                        self.state.server_feeds.push(ServerCalendarFeed {
                            server_label: server_label.clone(),
                            kind: c.kind.clone(),
                            label: c.label.clone(),
                            fingerprint: c.fingerprint.clone(),
                        });
                    }
                }
            }
        }
    }

    /// Feed a winit event into the gameui `InputState`. Returns true when the
    /// event changed input and the window should be redrawn. The caller handles
    /// `CloseRequested` / `Resized` / `RedrawRequested` itself.
    pub fn on_window_event(&mut self, event: &WindowEvent) -> bool {
        let scale = self.window.scale_factor();
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.input.mouse_x = (position.x / scale) as f32;
                self.input.mouse_y = (position.y / scale) as f32;
                true
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = *state == ElementState::Pressed;
                match button {
                    MouseButton::Left => {
                        if pressed && !self.input.mouse_down {
                            self.input.mouse_clicked = true;
                        } else if !pressed && self.input.mouse_down {
                            self.input.mouse_released = true;
                        }
                        self.input.mouse_down = pressed;
                    }
                    MouseButton::Right => {
                        if pressed && !self.input.mouse_right_down {
                            self.input.mouse_right_clicked = true;
                        } else if !pressed && self.input.mouse_right_down {
                            self.input.mouse_right_released = true;
                        }
                        self.input.mouse_right_down = pressed;
                    }
                    MouseButton::Middle => {
                        if pressed && !self.input.mouse_middle_down {
                            self.input.mouse_middle_clicked = true;
                        } else if !pressed && self.input.mouse_middle_down {
                            self.input.mouse_middle_released = true;
                        }
                        self.input.mouse_middle_down = pressed;
                    }
                    _ => {}
                }
                true
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.input.scroll_delta = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(p) => (p.y / 20.0) as f32,
                };
                true
            }
            WindowEvent::KeyboardInput { event: ke, .. } => {
                let pressed = ke.state == ElementState::Pressed;
                if let PhysicalKey::Code(code) = ke.physical_key {
                    match code {
                        KeyCode::ArrowLeft => self.input.key_left = pressed,
                        KeyCode::ArrowRight => self.input.key_right = pressed,
                        KeyCode::ArrowUp => self.input.key_up = pressed,
                        KeyCode::ArrowDown => self.input.key_down = pressed,
                        KeyCode::Home => self.input.key_home = pressed,
                        KeyCode::End => self.input.key_end = pressed,
                        KeyCode::Delete => self.input.key_delete = pressed,
                        KeyCode::Space if pressed => self.input.key_space = true,
                        KeyCode::Tab if pressed => self.input.key_tab = true,
                        KeyCode::Escape if pressed => self.input.key_escape = true,
                        KeyCode::Backspace if pressed => self.input.backspace_pressed = true,
                        KeyCode::Enter if pressed => self.input.enter_pressed = true,
                        KeyCode::ShiftLeft | KeyCode::ShiftRight => {
                            self.input.shift_pressed = pressed;
                        }
                        KeyCode::ControlLeft | KeyCode::ControlRight => {
                            self.input.ctrl_pressed = pressed;
                        }
                        #[cfg(target_os = "macos")]
                        KeyCode::SuperLeft | KeyCode::SuperRight => {
                            self.input.ctrl_pressed = pressed;
                        }
                        KeyCode::KeyA if pressed && self.input.ctrl_pressed => {
                            self.input.key_select_all = true;
                        }
                        KeyCode::KeyX if pressed && self.input.ctrl_pressed => {
                            self.input.key_cut = true;
                        }
                        KeyCode::KeyC if pressed && self.input.ctrl_pressed => {
                            self.input.key_copy = true;
                        }
                        KeyCode::KeyV if pressed && self.input.ctrl_pressed => {
                            self.input.key_paste = true;
                        }
                        _ => {}
                    }
                }
                // winit 0.30 delivers typed characters via `KeyEvent::text`.
                if pressed && let Some(text) = &ke.text {
                    for c in text.chars() {
                        if !c.is_control() {
                            self.input.text_input.push(c);
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Build and render one frame. The GPU renderer + atlas are shared via
    /// `host`; this window supplies its own state/input/theme/layers.
    pub fn render(&mut self, host: &mut UiHost, gpu: &GpuContext) {
        self.sync_connection_status();

        let scale = self.window.scale_factor() as f32;
        let (w_px, h_px) = self.surface.size;
        let logical_w = w_px as f32 / scale;
        let logical_h = h_px as f32 / scale;

        // Classify this frame's pointer gesture before deriving any input view.
        let t = self.start.elapsed().as_secs_f64();
        self.drag.update(&mut self.input);
        self.clicks.update(&mut self.input, t);

        // Destructure into disjoint field borrows so the UiContext can hold
        // `layers`/`ui_state`/`theme` while the build closure mutates `state`.
        let Self {
            state,
            ui_state,
            layers,
            input,
            theme,
            result,
            event_proxy,
            last_content_height,
            render_stats,
            pending_play_sound,
            ..
        } = self;

        layers.clear();
        wgpu_gameui::map_keyboard(input);

        // Per-frame setup on the RAW input — `begin_frame` folds in the
        // dropdown/focus/anim per-frame state and seeds the auto-advance gap.
        // Then float the open dropdown's popup layer (from last frame's
        // geometry) so `input_for_base` masks clicks to widgets sitting behind
        // the open list, and derive the base-layer input the form widgets see.
        ui_state.begin_frame(input, theme, 0.0, &ManualNav);
        let dropdown_popup = ui_state.push_dropdown_layer(layers);
        let base_input = layers.input_for_base(input);

        let margin = 12.0;
        let bar_h = 40.0;
        let view_w = (logical_w - margin * 2.0).max(0.0);
        ui_state.scroll.content_size = [view_w, *last_content_height];

        let content_h = {
            let mut ui = UiContext::interactive_layers(layers, &base_input, ui_state, theme);
            build_ui(
                &mut ui,
                state,
                result,
                Some(event_proxy),
                pending_play_sound,
                logical_w,
                logical_h,
                margin,
                bar_h,
            )
        };
        *last_content_height = content_h.max(1.0);

        // Draw the open dropdown's floating option list into the popup layer and
        // apply any selection. Must run BEFORE `end_frame`, which dismisses the
        // dropdown on click-outside / Escape.
        if let Some((id, idx)) =
            ui_state.draw_dropdown_layer(layers, dropdown_popup, &StyleResolver::new(theme), input)
        {
            apply_dropdown(state, id, idx);
        }
        ui_state.end_frame(layers.layers());

        *render_stats = crate::ui::render_surface_layers(
            host,
            gpu,
            &self.surface,
            scale,
            theme.background,
            layers,
        );

        self.input.end_frame();

        if let Some(name) = self.pending_play_sound.take() {
            sound::play_sound(&name);
        }
    }

    pub fn take_result(&mut self) -> Option<SettingsResult> {
        self.result.take()
    }

    /// Record the outcome of a Test for exactly these values. Ignored when
    /// the test was not started from this window (e.g. it was reopened).
    pub fn set_test_result(&mut self, url: &str, secret: &str, outcome: Result<(), String>) {
        if let Some(slot) = self
            .state
            .server_tests
            .get_mut(&(url.to_string(), secret.to_string()))
        {
            *slot = match outcome {
                Ok(()) => ServerTest::Passed,
                Err(e) => ServerTest::Failed(e),
            };
            self.window.request_redraw();
        }
    }
}

// ── UI building (free functions over the interactive UiContext) ─────────

/// Draw the whole settings form: a fixed bottom action bar plus a scrollable
/// content area. Returns the measured content height (for next frame's
/// scrollbar).
#[allow(clippy::too_many_arguments)]
fn build_ui(
    ui: &mut UiContext,
    state: &mut SettingsState,
    result: &mut Option<SettingsResult>,
    event_proxy: Option<&EventLoopProxy<AppEvent>>,
    pending_play_sound: &mut Option<String>,
    logical_w: f32,
    logical_h: f32,
    margin: f32,
    bar_h: f32,
) -> f32 {
    let view_w = (logical_w - margin * 2.0).max(0.0);
    let view_h = (logical_h - bar_h - margin * 2.0).max(0.0);

    // ── Fixed bottom action bar ──
    ui.debug_scope("settings.action_bar", |ui| {
        ui.push();
        ui.translate(margin, logical_h - bar_h + 6.0);
        ui.set_auto_advance(false);
        {
            ui.push();
            if ui.text_button("Save", Some(72.0), Some(28.0)) {
                apply_autostart_from_state(state);
                *result = Some(SettingsResult::Save(state.to_config()));
            }
            ui.pop();
            ui.push();
            ui.translate(80.0, 0.0);
            if ui.text_button("Cancel", Some(72.0), Some(28.0)) {
                *result = Some(SettingsResult::Cancel);
            }
            ui.pop();
            ui.push();
            ui.translate(view_w - 56.0, 7.0);
            ui.text_line(&format!("v{}", env!("CARGO_PKG_VERSION")), C_DIM);
            ui.pop();
        }
        ui.set_auto_advance(true);
        ui.pop();
    });

    // ── Scrollable content ──
    ui.push();
    ui.translate(margin, margin);
    let inner = ui.scroll_begin(Some(view_w), view_h);
    ui.push();
    ui.translate(inner.x, inner.y);
    let content_w = view_w - 16.0; // leave room for the scrollbar
    let y0 = ui.cursor()[1];
    ui.push_debug_scope("settings.scroll_content");

    ui.push_debug_scope("settings.identity");
    heading(ui, "Cross-Notifier Settings");
    gap(ui, 4.0);
    labeled_input(ui, "Name:", 56.0, ID_NAME, &mut state.name, "", 240.0);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.servers");
    draw_servers(ui, state, event_proxy, content_w);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.rules");
    draw_rules(ui, state, pending_play_sound, content_w);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.notifications");
    ui.text("Ongoing notifications:");
    ui.set_auto_advance(false);
    ui.text_line("Re-notify every", C_TEXT);
    number_u32(
        ui,
        ID_ONGOING_RENOTIFY,
        &mut state.ongoing_renotify_minutes,
        1,
        1440,
        126.0,
        72.0,
    );
    ui.push();
    ui.translate(204.0, 0.0);
    ui.text_line("minutes", C_DIM);
    ui.pop();
    ui.set_auto_advance(true);
    ui.advance_cursor(28.0);
    wrapped_line(
        ui,
        "Repeated deliveries update the notification center silently until this interval elapses.",
        C_DIM,
        content_w,
    );
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.calendar");
    draw_calendar(ui, state, content_w);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.appearance");
    draw_appearance(ui, state);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.startup");
    ui.text("Startup:");
    state.autostart_enabled = ui.checkbox("Start automatically on login", state.autostart_enabled);
    ui.pop_debug_scope();

    section_sep(ui);
    ui.push_debug_scope("settings.debug");
    ui.text("Debug:");
    state.debug_font_metrics = ui.checkbox("Show font metrics overlay", state.debug_font_metrics);
    ui.pop_debug_scope();

    gap(ui, 12.0);
    let height = ui.cursor()[1] - y0;
    ui.pop_debug_scope();
    ui.pop();
    ui.scroll_end();
    ui.pop();
    height
}

fn draw_servers(
    ui: &mut UiContext,
    state: &mut SettingsState,
    event_proxy: Option<&EventLoopProxy<AppEvent>>,
    content_w: f32,
) {
    ui.text("Notification Servers:");
    gap(ui, 2.0);

    let mut to_remove: Option<usize> = None;
    let row_h = 24.0;

    for i in 0..state.servers.len() {
        // Row: [status dot] Label [..] URL [..] Secret [..] Test  X
        ui.set_auto_advance(false);
        let label_size = ui.text_line_size("Label");
        let url_label_size = ui.text_line_size("URL");
        let secret_label_size = ui.text_line_size("Secret");
        let test_size = ui.text_button_size("Test");

        const DOT: NodeId = NodeId(1);
        const LABEL_CAPTION: NodeId = NodeId(2);
        const LABEL_INPUT: NodeId = NodeId(3);
        const URL_CAPTION: NodeId = NodeId(4);
        const URL_INPUT: NodeId = NodeId(5);
        const SECRET_CAPTION: NodeId = NodeId(6);
        const SECRET_INPUT: NodeId = NodeId(7);
        const TEST: NodeId = NodeId(8);
        const REMOVE: NodeId = NodeId(9);

        let row = HStack::from_children(
            8.0,
            [
                StackChild::fixed(10.0, 10.0)
                    .align(CrossAlign::Center)
                    .id(DOT),
                StackChild::fit(label_size.0, label_size.1)
                    .align(CrossAlign::Center)
                    .id(LABEL_CAPTION),
                StackChild::fixed(70.0, row_h).id(LABEL_INPUT),
                StackChild::fit(url_label_size.0, url_label_size.1)
                    .align(CrossAlign::Center)
                    .id(URL_CAPTION),
                StackChild::fixed(180.0, row_h).id(URL_INPUT),
                StackChild::fit(secret_label_size.0, secret_label_size.1)
                    .align(CrossAlign::Center)
                    .id(SECRET_CAPTION),
                StackChild::fixed(90.0, row_h).id(SECRET_INPUT),
                StackChild::fit(test_size.0, row_h).id(TEST),
                StackChild::fixed(24.0, row_h).id(REMOVE),
            ],
        )
        .layout(Rect::new(0.0, 0.0, content_w, row_h));
        let cell = |id| row.get_by_id(id).expect("server row slot");

        ui.draw_in_rect(cell(LABEL_CAPTION), false, |ui| {
            ui.text_line("Label", C_DIM);
        });
        ui.draw_in_rect(cell(LABEL_INPUT), false, |ui| {
            ui.text_input(
                ID_SRV_LABEL + i as u64,
                &mut state.servers[i].label,
                "Work",
                Some(70.0),
            );
        });
        ui.draw_in_rect(cell(URL_CAPTION), false, |ui| {
            ui.text_line("URL", C_DIM);
        });
        ui.draw_in_rect(cell(URL_INPUT), false, |ui| {
            ui.text_input(
                ID_SRV_URL + i as u64,
                &mut state.servers[i].url,
                "ws://host:9876/ws",
                Some(180.0),
            );
        });
        ui.draw_in_rect(cell(SECRET_CAPTION), false, |ui| {
            ui.text_line("Secret", C_DIM);
        });
        ui.draw_in_rect(cell(SECRET_INPUT), false, |ui| {
            ui.password_input(
                ID_SRV_SECRET + i as u64,
                &mut state.servers[i].secret,
                "",
                Some(90.0),
            );
        });

        // Status comes after the inputs so it already reflects this
        // frame's edits.
        let status = row_status(&state.servers[i], &state.server_tests);
        ui.draw_in_rect(cell(DOT), false, |ui| {
            ui.rounded_rect(10.0, 10.0, 5.0, status_dot(&status));
        });

        let can_test = !state.servers[i].url.is_empty() && status != RowStatus::Testing;
        ui.draw_in_rect(cell(TEST), false, |ui| {
            ui.enabled_scope(can_test, |ui| {
                if ui.text_button("Test", None, Some(row_h))
                    && let Some(event_proxy) = event_proxy
                {
                    let (url, secret) = state.servers[i].form_key();
                    state
                        .server_tests
                        .insert((url.clone(), secret.clone()), ServerTest::Running);
                    let _ = event_proxy.send_event(AppEvent::TestServer { url, secret });
                }
            });
        });
        ui.draw_in_rect(cell(REMOVE), false, |ui| {
            if ui.icon_button(wgpu_gameui::PhosphorIcon::X, Some(24.0), Some(row_h)) {
                to_remove = Some(i);
            }
        });

        ui.set_auto_advance(true);
        ui.advance_cursor(row_h + 2.0);

        // One line under the row saying what the dot means.
        let entry = &state.servers[i];
        if let Some((message, color)) = row_message(&status, entry.is_live(), !entry.url.is_empty())
        {
            ui.push();
            ui.translate(18.0, 0.0);
            ui.text_line(&message, color);
            ui.pop();
            ui.advance_cursor(18.0);
        }
    }

    if let Some(idx) = to_remove {
        state.servers.remove(idx);
    }

    gap(ui, 2.0);
    if ui.text_button("+ Add Server", None, Some(24.0)) {
        state.servers.push(ServerEntry::blank());
    }
    let _ = content_w;
}

fn status_dot(status: &RowStatus) -> [f32; 4] {
    match status {
        RowStatus::Connected | RowStatus::TestPassed => C_OK,
        RowStatus::Disconnected(Some(_)) | RowStatus::TestFailed(_) => C_ERR,
        RowStatus::Testing => C_WARN,
        RowStatus::Disconnected(None) | RowStatus::Untested => C_GRAY,
    }
}

/// The line shown under a server row, if any.
fn row_message(status: &RowStatus, is_live: bool, has_url: bool) -> Option<(String, [f32; 4])> {
    match status {
        RowStatus::Connected | RowStatus::Disconnected(None) => None,
        RowStatus::Disconnected(Some(err)) | RowStatus::TestFailed(err) => {
            Some((format!("⚠ {err}"), C_ERR))
        }
        RowStatus::Testing => Some(("Testing…".to_string(), C_DIM)),
        RowStatus::TestPassed if is_live => Some(("Connection OK".to_string(), C_OK)),
        RowStatus::TestPassed => Some((
            "Connection OK. Save to start using these values.".to_string(),
            C_OK,
        )),
        RowStatus::Untested if has_url => Some((
            "Not in use until saved. Press Test to check these values.".to_string(),
            C_DIM,
        )),
        RowStatus::Untested => None,
    }
}

fn draw_rules(
    ui: &mut UiContext,
    state: &mut SettingsState,
    pending_play_sound: &mut Option<String>,
    content_w: f32,
) {
    ui.text("Notification Rules:");
    state.rules_enabled = ui.checkbox("Enable notification rules", state.rules_enabled);

    if !state.rules_enabled {
        return;
    }
    gap(ui, 2.0);

    // "Any Server" + server labels, as owned strings then &str for the dropdown.
    let server_options: Vec<String> = std::iter::once("Any Server".to_string())
        .chain(state.servers.iter().map(|s| {
            if s.label.is_empty() {
                s.url.clone()
            } else {
                s.label.clone()
            }
        }))
        .collect();
    let server_refs: Vec<&str> = server_options.iter().map(|s| s.as_str()).collect();

    let sound_opts = sound_options();
    let sound_refs: Vec<&str> = sound_opts.iter().map(|s| s.as_str()).collect();
    let custom_idx = custom_sound_idx();

    let mut to_remove: Option<usize> = None;

    for i in 0..state.rules.len() {
        // Card background: two rows of controls.
        let card_h = 66.0;
        ui.rounded_rect(content_w, card_h, 4.0, [0.149, 0.149, 0.172, 1.0]);

        // Row 1: If [server] Source [..] [status] Pattern [..]  X
        ui.set_auto_advance(false);
        let mut x = 8.0;
        let if_w = ui.text_line_size("If:").0;
        ui.push();
        ui.translate(x, 12.0);
        ui.text_line("If:", C_DIM);
        ui.pop();
        x += if_w + 8.0;
        let server_idx = state.rules[i]
            .server_idx
            .min(server_refs.len().saturating_sub(1));
        let server_w = ui.dropdown_size(&server_refs, server_idx).0;
        ui.push();
        ui.translate(x, 6.0);
        ui.dropdown(DD_SERVER_BASE + i as u64, &server_refs, server_idx, None);
        ui.pop();
        x += server_w + 8.0;
        let source_w = ui.text_line_size("Source").0;
        ui.push();
        ui.translate(x, 10.0);
        ui.text_line("Source", C_DIM);
        ui.pop();
        x += source_w + 8.0;
        ui.push();
        ui.translate(x, 6.0);
        ui.text_input(
            ID_RULE_SOURCE + i as u64,
            &mut state.rules[i].source,
            "any",
            Some(70.0),
        );
        ui.pop();
        x += 78.0;
        let status_w = ui
            .dropdown_size(STATUS_OPTIONS, state.rules[i].status_idx)
            .0;
        ui.push();
        ui.translate(x, 6.0);
        ui.dropdown(
            DD_STATUS_BASE + i as u64,
            STATUS_OPTIONS,
            state.rules[i].status_idx,
            None,
        );
        ui.pop();
        x += status_w + 8.0;
        let pattern_label_w = ui.text_line_size("Pat").0;
        ui.push();
        ui.translate(x, 10.0);
        ui.text_line("Pat", C_DIM);
        ui.pop();
        x += pattern_label_w + 8.0;
        ui.push();
        ui.translate(x, 6.0);
        ui.text_input(
            ID_RULE_PATTERN + i as u64,
            &mut state.rules[i].pattern,
            "regex",
            Some(70.0),
        );
        ui.pop();
        x += 78.0;
        ui.push();
        ui.translate(x, 6.0);
        if ui.icon_button(wgpu_gameui::PhosphorIcon::X, Some(24.0), Some(24.0)) {
            to_remove = Some(i);
        }
        ui.pop();

        // Row 2: Then [action]  (Normal only) [sound] ...  ▶
        let mut x2 = 8.0;
        let then_w = ui.text_line_size("Then:").0;
        ui.push();
        ui.translate(x2, 42.0);
        ui.text_line("Then:", C_DIM);
        ui.pop();
        x2 += then_w + 8.0;
        let action_w = ui
            .dropdown_size(ACTION_OPTIONS, state.rules[i].action_idx)
            .0;
        ui.push();
        ui.translate(x2, 38.0);
        ui.dropdown(
            DD_ACTION_BASE + i as u64,
            ACTION_OPTIONS,
            state.rules[i].action_idx,
            None,
        );
        ui.pop();
        x2 += action_w + 8.0;

        if state.rules[i].action_idx == 0 {
            let sound_idx = state.rules[i]
                .sound_idx
                .min(sound_refs.len().saturating_sub(1));
            let sound_w = ui.dropdown_size(&sound_refs, sound_idx).0;
            ui.push();
            ui.translate(x2, 38.0);
            ui.dropdown(DD_SOUND_BASE + i as u64, &sound_refs, sound_idx, None);
            ui.pop();
            x2 += sound_w + 8.0;

            let browse_w = ui.text_button_size("...").0;
            ui.push();
            ui.translate(x2, 38.0);
            if ui.text_button("...", None, Some(24.0))
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Audio", &["wav", "mp3", "ogg", "flac"])
                    .pick_file()
            {
                state.rules[i].custom_sound = path.to_string_lossy().to_string();
                state.rules[i].sound_idx = custom_idx;
            }
            ui.pop();
            x2 += browse_w + 8.0;

            // Show the chosen custom file name inline.
            if state.rules[i].sound_idx == custom_idx && !state.rules[i].custom_sound.is_empty() {
                let name = std::path::Path::new(&state.rules[i].custom_sound)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                ui.push();
                ui.translate(x2, 42.0);
                ui.text_line(&name, C_DIM);
                ui.pop();
                x2 += 90.0;
            }

            let has_sound = if state.rules[i].sound_idx == custom_idx {
                !state.rules[i].custom_sound.is_empty()
            } else {
                state.rules[i].sound_idx > 0
            };
            if has_sound {
                ui.push();
                ui.translate(x2, 38.0);
                if ui.icon_button(wgpu_gameui::PhosphorIcon::Play, Some(28.0), Some(24.0)) {
                    let name = if state.rules[i].sound_idx == custom_idx {
                        state.rules[i].custom_sound.clone()
                    } else {
                        sound_opts
                            .get(state.rules[i].sound_idx)
                            .cloned()
                            .unwrap_or_default()
                    };
                    *pending_play_sound = Some(name);
                }
                ui.pop();
            }
        }

        ui.set_auto_advance(true);
        ui.advance_cursor(card_h + 6.0);
    }

    if let Some(idx) = to_remove {
        state.rules.remove(idx);
    }

    if ui.text_button("+ Add Rule", None, Some(24.0)) {
        state.rules.push(RuleEntry {
            server_idx: 0,
            source: String::new(),
            status_idx: 0,
            pattern: String::new(),
            sound_idx: 0,
            custom_sound: String::new(),
            action_idx: 0,
        });
    }
}

fn draw_calendar(ui: &mut UiContext, state: &mut SettingsState, content_w: f32) {
    ui.text("Calendar:");

    // Server-side feeds (display only).
    if !state.server_feeds.is_empty() {
        let local_fp = state.calendar.as_ref().and_then(|c| c.fingerprint());
        ui.text_line(
            &format!("Server-side calendar feeds ({})", state.server_feeds.len()),
            C_TEXT,
        );
        ui.advance_cursor(18.0);
        for feed in &state.server_feeds {
            wrapped_line(
                ui,
                &format!(
                    "• {} — {} ({})   id: {}",
                    feed.server_label,
                    feed.label,
                    kind_pretty(&feed.kind),
                    feed.fingerprint
                ),
                C_DIM,
                content_w,
            );
            if let Some(local) = &local_fp {
                let msg = if local == &feed.fingerprint {
                    "  ⚠ Same calendar as your local config — you'll see every reminder twice."
                } else {
                    "  ⚠ Different from your local calendar — you'll receive reminders from BOTH."
                };
                wrapped_line(ui, msg, C_WARN, content_w);
            }
        }
        if local_fp.is_none() && state.calendar.is_some() {
            wrapped_line(
                ui,
                "Local calendar source is incomplete; can't compare yet.",
                C_DIM,
                content_w,
            );
        }
        gap(ui, 2.0);
    }

    let mut enabled = state.calendar.is_some();
    let new_enabled = ui.checkbox("Enable calendar reminders", enabled);
    if new_enabled != enabled {
        enabled = new_enabled;
        if enabled {
            state.calendar = Some(CalendarEntry::default());
        } else {
            state.calendar = None;
        }
    }

    let Some(cal) = state.calendar.as_mut() else {
        return;
    };

    gap(ui, 2.0);
    // Source selector (vertical radio group; kind string <-> index).
    let src_idx = match cal.kind.as_str() {
        "icsUrl" => 1,
        "icsFile" => 2,
        _ => 0,
    };
    let picked = ui.radio_group(&["CalDAV", "ICS URL", "ICS File"], src_idx);
    if picked != src_idx {
        cal.kind = match picked {
            1 => "icsUrl".into(),
            2 => "icsFile".into(),
            _ => "caldav".into(),
        };
    }

    gap(ui, 2.0);
    match cal.kind.as_str() {
        "icsFile" => {
            ui.set_auto_advance(false);
            ui.push();
            ui.translate(0.0, 4.0);
            ui.text_line("File", C_DIM);
            ui.pop();
            ui.push();
            ui.translate(40.0, 0.0);
            ui.text_input(
                ID_CAL_PATH,
                &mut cal.path,
                "/path/to/calendar.ics",
                Some(360.0),
            );
            ui.pop();
            ui.push();
            ui.translate(408.0, 0.0);
            if ui.text_button("Browse…", Some(78.0), Some(24.0))
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("iCalendar", &["ics"])
                    .pick_file()
            {
                cal.path = p.to_string_lossy().into_owned();
            }
            ui.pop();
            ui.set_auto_advance(true);
            ui.advance_cursor(28.0);
        }
        _ => {
            let (label, hint) = if cal.kind == "icsUrl" {
                ("URL", "https://example.com/cal.ics")
            } else {
                ("Endpoint", "https://caldav.example.com/dav/…/")
            };
            labeled_input(
                ui,
                label,
                68.0,
                ID_CAL_ENDPOINT,
                &mut cal.endpoint,
                hint,
                400.0,
            );
            // User + password on one row.
            ui.set_auto_advance(false);
            ui.push();
            ui.translate(0.0, 4.0);
            ui.text_line("User", C_DIM);
            ui.pop();
            ui.push();
            ui.translate(40.0, 0.0);
            ui.text_input(
                ID_CAL_USER,
                &mut cal.user,
                if cal.kind == "icsUrl" {
                    "(optional)"
                } else {
                    "email"
                },
                Some(200.0),
            );
            ui.pop();
            ui.push();
            ui.translate(250.0, 4.0);
            ui.text_line("Pass", C_DIM);
            ui.pop();
            ui.push();
            ui.translate(290.0, 0.0);
            ui.password_input(
                ID_CAL_PASSWORD,
                &mut cal.password,
                "app password",
                Some(180.0),
            );
            ui.pop();
            ui.set_auto_advance(true);
            ui.advance_cursor(28.0);
        }
    }

    gap(ui, 2.0);
    // Look ahead / refresh / snooze on one row.
    ui.set_auto_advance(false);
    let mut x = 0.0;
    ui.push();
    ui.translate(x, 4.0);
    ui.text_line("Look ahead", C_DIM);
    ui.pop();
    x += 76.0;
    number_u32(ui, ID_CAL_HORIZON, &mut cal.horizon_hours, 1, 720, x, 64.0);
    x += 66.0;
    ui.push();
    ui.translate(x, 4.0);
    ui.text_line("h  Refresh", C_DIM);
    ui.pop();
    x += 72.0;
    number_u32(
        ui,
        ID_CAL_REFRESH,
        &mut cal.refresh_minutes,
        1,
        240,
        x,
        64.0,
    );
    x += 66.0;
    ui.push();
    ui.translate(x, 4.0);
    ui.text_line("m  Snooze", C_DIM);
    ui.pop();
    x += 72.0;
    number_u32(ui, ID_CAL_SNOOZE, &mut cal.snooze_hours, 1, 24, x, 64.0);
    x += 66.0;
    ui.push();
    ui.translate(x, 4.0);
    ui.text_line("h", C_DIM);
    ui.pop();
    ui.set_auto_advance(true);
    ui.advance_cursor(28.0);

    gap(ui, 2.0);
    cal.summary_enabled = ui.checkbox("Daily summary", cal.summary_enabled);
    if cal.summary_enabled {
        ui.set_auto_advance(false);
        ui.push();
        ui.translate(0.0, 4.0);
        ui.text_line("at", C_DIM);
        ui.pop();
        number_u32(
            ui,
            ID_CAL_SUM_HOUR,
            &mut cal.summary_hour,
            0,
            23,
            24.0,
            56.0,
        );
        ui.push();
        ui.translate(84.0, 4.0);
        ui.text_line(":", C_DIM);
        ui.pop();
        number_u32(
            ui,
            ID_CAL_SUM_MIN,
            &mut cal.summary_minute,
            0,
            59,
            96.0,
            56.0,
        );
        ui.push();
        ui.translate(158.0, 4.0);
        ui.text_line("(local time — tomorrow's agenda)", C_DIM);
        ui.pop();
        ui.set_auto_advance(true);
        ui.advance_cursor(28.0);
    }
    let _ = content_w;
}

fn draw_appearance(ui: &mut UiContext, state: &mut SettingsState) {
    ui.text("Appearance:");
    ui.set_auto_advance(false);
    ui.push();
    ui.translate(0.0, 4.0);
    ui.text_line("Tray icon", C_DIM);
    ui.pop();
    let sel = match state.tray_icon_style {
        TrayIconStyle::Auto => 0,
        TrayIconStyle::Light => 1,
        TrayIconStyle::Dark => 2,
    };
    ui.push();
    ui.translate(70.0, 0.0);
    ui.dropdown(DD_TRAY, TRAY_OPTIONS, sel, Some(160.0));
    ui.pop();
    ui.set_auto_advance(true);
    ui.advance_cursor(28.0);
    if cfg!(target_os = "macos") {
        ui.text_line("(macOS handles tray inversion automatically)", C_DIM);
        ui.advance_cursor(18.0);
    }
    ui.text_line(
        "Plasma users: if auto-detect picks the wrong variant, choose it here.",
        C_DIM,
    );
    ui.advance_cursor(18.0);
}

/// Apply a dropdown selection to the matching state field, decoded from the id
/// namespaces above.
fn apply_dropdown(state: &mut SettingsState, id: u64, idx: usize) {
    if id == DD_TRAY {
        state.tray_icon_style = match idx {
            1 => TrayIconStyle::Light,
            2 => TrayIconStyle::Dark,
            _ => TrayIconStyle::Auto,
        };
    } else if id >= DD_ACTION_BASE {
        if let Some(r) = state.rules.get_mut((id - DD_ACTION_BASE) as usize) {
            r.action_idx = idx;
        }
    } else if id >= DD_SOUND_BASE {
        if let Some(r) = state.rules.get_mut((id - DD_SOUND_BASE) as usize) {
            r.sound_idx = idx;
        }
    } else if id >= DD_STATUS_BASE {
        if let Some(r) = state.rules.get_mut((id - DD_STATUS_BASE) as usize) {
            r.status_idx = idx;
        }
    } else if id >= DD_SERVER_BASE
        && let Some(r) = state.rules.get_mut((id - DD_SERVER_BASE) as usize)
    {
        r.server_idx = idx;
    }
}

// ── Small layout helpers ───────────────────────────────────────────────

/// A section heading in the title font. `push`/`pop` scopes the larger font,
/// but the auto-advance a `text()` verb would do is discarded by `pop` (it
/// mutates the pushed transform), so we advance the outer cursor explicitly.
fn heading(ui: &mut UiContext, title: &str) {
    ui.push();
    ui.font_size(18.0);
    ui.text_line(title, C_TEXT);
    ui.pop();
    ui.advance_cursor(24.0);
}

/// A horizontal separator with vertical breathing room around it.
fn section_sep(ui: &mut UiContext) {
    gap(ui, 8.0);
    ui.separator();
    gap(ui, 4.0);
}

/// Advance the vertical cursor by `dy` without drawing anything.
fn gap(ui: &mut UiContext, dy: f32) {
    ui.advance_cursor(dy);
}

/// Draw wrapping informational text and advance by its actual line-box height.
fn wrapped_line(ui: &mut UiContext, text: &str, color: [f32; 4], max_width: f32) {
    let (_, height) = ui.wrapped_text(text, color, max_width);
    ui.advance_cursor(height.max(ui.current_font().size));
}

/// One `label: [text input]` row on a single line.
fn labeled_input(
    ui: &mut UiContext,
    label: &str,
    min_label_w: f32,
    id: FocusId,
    buf: &mut String,
    hint: &str,
    field_w: f32,
) {
    ui.set_auto_advance(false);
    let label_w = (ui.text_line_size(label).0 + 8.0).max(min_label_w);
    ui.push();
    ui.translate(0.0, 4.0);
    ui.text_line(label, C_DIM);
    ui.pop();
    ui.push();
    ui.translate(label_w, 0.0);
    ui.text_input(id, buf, hint, Some(field_w));
    ui.pop();
    ui.set_auto_advance(true);
    ui.advance_cursor(28.0);
}

/// A `number_input` bound to a `u32` field, placed at horizontal offset `x`
/// within the current (auto-advance-disabled) row.
fn number_u32(
    ui: &mut UiContext,
    id: FocusId,
    value: &mut u32,
    min: u32,
    max: u32,
    x: f32,
    w: f32,
) {
    let mut v = *value as f64;
    ui.push();
    ui.translate(x, 0.0);
    if ui.number_input(id, &mut v, min as f64, max as f64, 1.0, 0, Some(w)) {
        *value = (v.round() as i64).clamp(min as i64, max as i64) as u32;
    }
    ui.pop();
}

/// Flatten the per-server calendar advertisements into a single list,
/// attributing each entry to the server that sent it.
fn collect_server_feeds(
    servers: &[crate::config::Server],
    connection_status: &HashMap<String, ConnectionState>,
) -> Vec<ServerCalendarFeed> {
    let mut out = Vec::new();
    for s in servers {
        let Some(st) = connection_status.get(&s.url) else {
            continue;
        };
        let server_label = if s.label.is_empty() {
            s.url.clone()
        } else {
            s.label.clone()
        };
        for c in &st.server_calendars {
            out.push(ServerCalendarFeed {
                server_label: server_label.clone(),
                kind: c.kind.clone(),
                label: c.label.clone(),
                fingerprint: c.fingerprint.clone(),
            });
        }
    }
    out
}

/// Map the wire `kind` discriminator to a UI-friendly short name.
fn kind_pretty(kind: &str) -> &'static str {
    match kind {
        KIND_CALDAV => "CalDAV",
        KIND_ICS_URL => "ICS URL",
        KIND_ICS_FILE => "ICS File",
        _ => "calendar",
    }
}

fn apply_autostart_from_state(state: &SettingsState) {
    let currently_installed = autostart::is_autostart_installed();
    if state.autostart_enabled
        && !currently_installed
        && let Err(e) = autostart::install_autostart()
    {
        tracing::error!("Failed to install autostart: {}", e);
    } else if !state.autostart_enabled
        && currently_installed
        && let Err(e) = autostart::uninstall_autostart()
    {
        tracing::error!("Failed to uninstall autostart: {}", e);
    }
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu_gameui::debug::LintConfig;
    use wgpu_gameui::{DebugReport, HeadlessGpu, shared_font_system, write_png};

    const TEST_W: f32 = 700.0;
    const TEST_H: f32 = 700.0;

    fn build_state_layers(
        mut state: SettingsState,
        width: f32,
        height: f32,
    ) -> (LayerStack, SettingsState) {
        let theme = crate::ui::theme();
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let mut ui_state = UiState::new();
        let mut input = InputState::default();
        let mut result = None;
        let mut pending_sound = None;

        ui_state.begin_frame(&mut input, &theme, 0.0, &ManualNav);
        let dropdown_popup = ui_state.push_dropdown_layer(&mut layers);
        let base_input = layers.input_for_base(&input);
        let margin = 12.0;
        let bar_h = 40.0;
        ui_state.scroll.content_size = [(width - margin * 2.0).max(0.0), 2000.0];
        {
            let mut ui =
                UiContext::interactive_layers(&mut layers, &base_input, &mut ui_state, &theme);
            build_ui(
                &mut ui,
                &mut state,
                &mut result,
                None,
                &mut pending_sound,
                width,
                height,
                margin,
                bar_h,
            );
        }
        let _ = ui_state.draw_dropdown_layer(
            &mut layers,
            dropdown_popup,
            &StyleResolver::new(&theme),
            &input,
        );
        ui_state.end_frame(layers.layers());
        (layers, state)
    }

    fn assert_settings_layout_clean(config: &Config, width: f32, height: f32) {
        assert_settings_state_layout_clean(
            SettingsState::from_config(config, &HashMap::new()),
            width,
            height,
        );
    }

    fn assert_settings_state_layout_clean(state: SettingsState, width: f32, height: f32) {
        let (mut layers, _) = build_state_layers(state, width, height);
        // Scroll content legitimately extends beyond the physical screen and is
        // hidden by the ScrollView viewport. Keep all structural/clipping lints,
        // but do not classify those off-screen content rows as frame defects.
        let lints = LintConfig {
            off_screen: false,
            ..LintConfig::default()
        };
        let report = DebugReport::measured_layers(
            &mut layers,
            wgpu_gameui::layout::Rect::new(0.0, 0.0, width, height),
        )
        .with_lints(&lints);
        report.assert_clean();
        for name in [
            "settings.action_bar",
            "settings.scroll_content",
            "settings.identity",
            "settings.servers",
            "settings.rules",
            "settings.notifications",
            "settings.calendar",
            "settings.appearance",
            "settings.startup",
            "settings.debug",
        ] {
            assert!(
                report.node(name).is_some(),
                "missing {name}:\n{}",
                report.to_text()
            );
        }
        assert_eq!(
            layers.base().dropped_degenerate(),
            0,
            "{}",
            report.to_text()
        );
    }

    fn make_test_config() -> Config {
        Config {
            name: "Test".to_string(),
            servers: vec![
                Server {
                    url: "ws://host1:9876/ws".to_string(),
                    secret: "secret1".to_string(),
                    label: "Work".to_string(),
                },
                Server {
                    url: "ws://host2:9876/ws".to_string(),
                    secret: "secret2".to_string(),
                    label: "Home".to_string(),
                },
            ],
            rules: RulesConfig {
                enabled: true,
                rules: vec![
                    NotificationRule {
                        server: "Work".to_string(),
                        source: "jenkins".to_string(),
                        status: "error".to_string(),
                        pattern: "deploy".to_string(),
                        sound: "Bell".to_string(),
                        action: RuleAction::Normal,
                        suppress: false,
                    },
                    NotificationRule {
                        server: String::new(),
                        source: String::new(),
                        status: String::new(),
                        pattern: String::new(),
                        sound: String::new(),
                        action: RuleAction::Dismiss,
                        suppress: false,
                    },
                ],
            },
            center_panel: CenterPanelConfig::default(),
            ongoing_renotify_minutes: 45,
            calendar: None,
            debug_font_metrics: true,
            tray_icon_style: TrayIconStyle::Dark,
        }
    }

    #[test]
    fn settings_default_frame_is_layout_clean() {
        assert_settings_layout_clean(&make_test_config(), TEST_W, TEST_H);
    }

    #[test]
    fn settings_empty_frame_is_layout_clean() {
        assert_settings_layout_clean(&Config::default(), TEST_W, TEST_H);
    }

    /// Generates PNG plus text/JSON layout reports beneath
    /// `bin/daemon/target/ui-screenshots/settings` for visual inspection.
    #[test]
    #[ignore = "writes a visual-inspection artifact and requires a wgpu adapter"]
    fn settings_screenshot() {
        let Some(mut gpu) = HeadlessGpu::new() else {
            eprintln!("No headless wgpu adapter; skipping settings screenshot");
            return;
        };
        let (mut layers, _) = build_state_layers(state_with_every_server_message(), TEST_W, TEST_H);
        let lints = LintConfig {
            off_screen: false,
            ..LintConfig::default()
        };
        let report = DebugReport::measured_layers(
            &mut layers,
            wgpu_gameui::layout::Rect::new(0.0, 0.0, TEST_W, TEST_H),
        )
        .with_lints(&lints);
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/settings");
        report.write_to_dir(output).expect("write settings report");
        let pixels = gpu.capture_layers(
            &layers,
            (TEST_W as u32, TEST_H as u32),
            wgpu_gameui::Srgb::new(crate::ui::theme().background),
        );
        write_png(
            output.join("frame.png"),
            &pixels,
            (TEST_W as u32, TEST_H as u32),
        )
        .expect("write settings screenshot");
        println!("wrote {}", output.join("frame.png").display());
    }

    #[test]
    fn test_settings_state_roundtrip() {
        let config = make_test_config();
        let status = HashMap::new();
        let state = SettingsState::from_config(&config, &status);
        let result = state.to_config();

        assert_eq!(result.name, "Test");
        assert_eq!(result.servers.len(), 2);
        assert_eq!(result.servers[0].label, "Work");
        assert_eq!(result.servers[0].url, "ws://host1:9876/ws");
        assert_eq!(result.servers[1].label, "Home");
        assert!(result.rules.enabled);
        assert_eq!(result.rules.rules.len(), 2);
        assert_eq!(result.rules.rules[0].server, "Work");
        assert_eq!(result.rules.rules[0].source, "jenkins");
        assert_eq!(result.rules.rules[0].status, "error");
        assert_eq!(result.rules.rules[0].pattern, "deploy");
        assert_eq!(result.rules.rules[0].sound, "Bell");
        assert_eq!(result.rules.rules[0].action, RuleAction::Normal);
        assert_eq!(result.rules.rules[1].action, RuleAction::Dismiss);
        assert!(result.debug_font_metrics);
        assert_eq!(result.tray_icon_style, TrayIconStyle::Dark);
        assert_eq!(result.ongoing_renotify_minutes, 45);
    }

    #[test]
    fn test_settings_state_empty_config() {
        let config = Config::default();
        let status = HashMap::new();
        let state = SettingsState::from_config(&config, &status);

        assert!(state.name.is_empty());
        assert!(state.servers.is_empty());
        assert!(!state.rules_enabled);
        assert!(state.rules.is_empty());
        assert_eq!(
            state.ongoing_renotify_minutes,
            crate::config::DEFAULT_ONGOING_RENOTIFY_MINUTES
        );
    }

    #[test]
    fn test_server_entry_roundtrip() {
        let server = Server {
            url: "ws://test:9876/ws".to_string(),
            secret: "s3cret".to_string(),
            label: "Test".to_string(),
        };
        let config = Config {
            servers: vec![server],
            ..Default::default()
        };
        let status = HashMap::new();
        let state = SettingsState::from_config(&config, &status);
        let result = state.to_config();

        assert_eq!(result.servers.len(), 1);
        assert_eq!(result.servers[0].url, "ws://test:9876/ws");
        assert_eq!(result.servers[0].secret, "s3cret");
        assert_eq!(result.servers[0].label, "Test");
    }

    #[test]
    fn test_rule_entry_roundtrip() {
        let config = Config {
            servers: vec![Server {
                url: "ws://host:9876/ws".to_string(),
                secret: "s".to_string(),
                label: "Prod".to_string(),
            }],
            rules: RulesConfig {
                enabled: true,
                rules: vec![NotificationRule {
                    server: "Prod".to_string(),
                    source: "ci".to_string(),
                    status: "warning".to_string(),
                    pattern: "test.*fail".to_string(),
                    sound: "tone:alert".to_string(),
                    action: RuleAction::Silent,
                    suppress: false,
                }],
            },
            ..Default::default()
        };
        let status = HashMap::new();
        let state = SettingsState::from_config(&config, &status);

        assert_eq!(state.rules[0].server_idx, 1); // "Prod" is first server
        assert_eq!(state.rules[0].status_idx, 3); // "warning" is index 3
        assert_eq!(state.rules[0].action_idx, 1); // Silent

        let result = state.to_config();
        assert_eq!(result.rules.rules[0].server, "Prod");
        assert_eq!(result.rules.rules[0].status, "warning");
        assert_eq!(result.rules.rules[0].pattern, "test.*fail");
        assert_eq!(result.rules.rules[0].sound, "tone:alert");
        assert_eq!(result.rules.rules[0].action, RuleAction::Silent);
    }

    fn saved_entry(connected: bool, last_error: Option<&str>) -> ServerEntry {
        ServerEntry {
            label: "Work".into(),
            url: "wss://host/ws".into(),
            secret: "saved".into(),
            live: Some(("wss://host/ws".into(), "saved".into())),
            connected,
            last_error: last_error.map(str::to_string),
        }
    }

    fn key(url: &str, secret: &str) -> (String, String) {
        (url.to_string(), secret.to_string())
    }

    #[test]
    fn unedited_row_shows_its_running_client() {
        let tests = HashMap::new();
        assert_eq!(
            row_status(&saved_entry(true, None), &tests),
            RowStatus::Connected
        );
        assert_eq!(
            row_status(&saved_entry(false, Some("boom")), &tests),
            RowStatus::Disconnected(Some("boom".into()))
        );
    }

    #[test]
    fn edited_secret_does_not_inherit_the_running_clients_status() {
        // The bug this replaces: the old secret's client was failing, the
        // user typed the new one, and the row kept describing the old one.
        let mut entry = saved_entry(false, Some("Secret rejected by server (401 Unauthorized)"));
        entry.secret = "new".into();
        assert_eq!(row_status(&entry, &HashMap::new()), RowStatus::Untested);

        let mut tests = HashMap::new();
        tests.insert(key("wss://host/ws", "new"), ServerTest::Passed);
        assert_eq!(row_status(&entry, &tests), RowStatus::TestPassed);
    }

    #[test]
    fn test_results_apply_only_to_the_exact_values_tested() {
        let mut tests = HashMap::new();
        tests.insert(key("wss://host/ws", "saved"), ServerTest::Running);
        let mut entry = saved_entry(true, None);
        assert_eq!(row_status(&entry, &tests), RowStatus::Testing);

        tests.insert(
            key("wss://host/ws", "saved"),
            ServerTest::Failed("nope".into()),
        );
        assert_eq!(
            row_status(&entry, &tests),
            RowStatus::TestFailed("nope".into())
        );

        // Typing one more character leaves that result behind.
        entry.secret.push('x');
        assert_eq!(row_status(&entry, &tests), RowStatus::Untested);
        // And typing it back brings it back.
        entry.secret.pop();
        assert_eq!(
            row_status(&entry, &tests),
            RowStatus::TestFailed("nope".into())
        );
    }

    #[test]
    fn new_rows_are_untested_until_tested() {
        let mut entry = ServerEntry::blank();
        entry.url = "wss://other/ws".into();
        assert_eq!(row_status(&entry, &HashMap::new()), RowStatus::Untested);
    }

    #[test]
    fn row_messages_say_whether_the_values_are_in_use() {
        assert_eq!(row_message(&RowStatus::Connected, true, true), None);
        assert_eq!(
            row_message(&RowStatus::TestPassed, true, true).unwrap().0,
            "Connection OK"
        );
        assert!(
            row_message(&RowStatus::TestPassed, false, true)
                .unwrap()
                .0
                .contains("Save")
        );
        assert!(
            row_message(&RowStatus::Untested, false, true)
                .unwrap()
                .0
                .contains("Test")
        );
        // An empty new row has nothing to say yet.
        assert_eq!(row_message(&RowStatus::Untested, false, false), None);
        assert_eq!(
            row_message(&RowStatus::TestFailed("bad".into()), false, true)
                .unwrap()
                .1,
            C_ERR
        );
    }

    /// Default config plus one server row for each status message.
    fn state_with_every_server_message() -> SettingsState {
        let mut config = make_test_config();
        for (i, label) in ["Edited", "Testing", "Passed", "Failed"].iter().enumerate() {
            config.servers.push(Server {
                url: format!("ws://host{}:9876/ws", i + 3),
                secret: "s".into(),
                label: label.to_string(),
            });
        }
        let mut state = SettingsState::from_config(&config, &HashMap::new());
        state.servers[2].secret = "edited".into();
        let tests = [
            (3, ServerTest::Running),
            (4, ServerTest::Passed),
            (
                5,
                ServerTest::Failed("Secret rejected by server (401 Unauthorized)".into()),
            ),
        ];
        for (row, outcome) in tests {
            state
                .server_tests
                .insert(state.servers[row].form_key(), outcome);
        }
        state
    }

    #[test]
    fn settings_frame_with_every_server_message_is_layout_clean() {
        let state = state_with_every_server_message();
        let statuses: Vec<RowStatus> = state
            .servers
            .iter()
            .map(|s| row_status(s, &state.server_tests))
            .collect();
        assert_eq!(statuses[2], RowStatus::Untested);
        assert_eq!(statuses[3], RowStatus::Testing);
        assert_eq!(statuses[4], RowStatus::TestPassed);
        assert!(matches!(statuses[5], RowStatus::TestFailed(_)));
        assert_settings_state_layout_clean(state, TEST_W, TEST_H);
    }

    #[test]
    fn test_empty_servers_filtered() {
        let config = Config::default();
        let status = HashMap::new();
        let mut state = SettingsState::from_config(&config, &status);

        // Add an empty server entry (user clicked + Add Server but didn't fill it)
        state.servers.push(ServerEntry::blank());

        let result = state.to_config();
        assert!(result.servers.is_empty()); // Empty entries should be filtered out
    }

    #[test]
    fn test_custom_sound_file_roundtrip() {
        let config = Config {
            rules: RulesConfig {
                enabled: true,
                rules: vec![NotificationRule {
                    server: String::new(),
                    source: String::new(),
                    status: String::new(),
                    pattern: String::new(),
                    sound: "/Users/test/sounds/alert.wav".to_string(),
                    action: RuleAction::Normal,
                    suppress: false,
                }],
            },
            ..Default::default()
        };
        let status = HashMap::new();
        let state = SettingsState::from_config(&config, &status);

        // Custom file should be stored in custom_sound, with sound_idx at custom marker
        assert_eq!(state.rules[0].sound_idx, custom_sound_idx());
        assert_eq!(state.rules[0].custom_sound, "/Users/test/sounds/alert.wav");

        let result = state.to_config();
        assert_eq!(result.rules.rules[0].sound, "/Users/test/sounds/alert.wav");
    }
}
