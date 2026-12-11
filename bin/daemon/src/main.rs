// Cross-Notifier Daemon
// Displays desktop notifications received from remote servers or local HTTP endpoint.
// Uses winit + wgpu for rendering, tokio for async networking.

mod app;
mod autostart;
mod card;
mod center;
mod client;
mod config;
mod dnd;
mod gpu;
mod icon;
mod notification;
mod protocol;
mod repeats;
mod rules;
mod server;
mod settings;
mod sound;
mod store;
mod theme;
mod tray;
mod ui;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use chrono::{Local, Utc};
use notify::{RecommendedWatcher, Watcher};
use tracing::info;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId, WindowLevel};

use app::{AppEvent, UpcomingEvent};
use config::Config;
use cross_notifier_calendar::{CalendarHandleSlot, CalendarService};
use cross_notifier_core::{ActionMessage as CoreActionMessage, CoreState};
use dnd::{Dnd, DndChoice};
use gpu::{GpuContext, WindowSurface};
use icon::IconCache;
use notification::{NotificationPayload, NotificationQueue};
use server::{ConnectionMap, ConnectionState};
use store::SharedStore;
use tray::TrayState;
use ui::UiHost;
use wgpu_gameui::{DrawList, LayerStack};

const NOTIFICATION_W: u32 = card::POPUP_W as u32;
const DEFAULT_PORT: u16 = 9876;

/// Where the popup window's top-left corner goes on a monitor: its top-right
/// corner. The window carries a transparent `card::MARGIN` on every side for
/// the card shadow, so the card itself lands 26px from the right edge and 40px
/// from the top (below the macOS menu bar). Positions and sizes are physical
/// pixels; the offsets are logical and scaled by `scale`.
fn popup_origin(monitor_pos: (i32, i32), monitor_size: (u32, u32), scale: f64) -> (i32, i32) {
    let phys_w = (NOTIFICATION_W as f64 * scale) as i32;
    let edge_x = 26.0 - card::MARGIN as f64;
    let edge_y = 40.0 - card::MARGIN as f64;
    (
        monitor_pos.0 + monitor_size.0 as i32 - phys_w - (edge_x * scale) as i32,
        monitor_pos.1 + (edge_y * scale) as i32,
    )
}

/// Start the WebSocket client for `srv`.
fn start_client(
    runtime: &tokio::runtime::Runtime,
    srv: &config::Server,
    client_name: &str,
    icons: &IconCache,
    proxy: &EventLoopProxy<AppEvent>,
) -> client::ClientHandle {
    // spawn_client starts a task, so it needs the runtime entered.
    let _guard = runtime.enter();
    client::spawn_client(
        srv.url.clone(),
        srv.secret.clone(),
        client_name.to_string(),
        srv.label.clone(),
        icons.clone(),
        proxy.clone(),
    )
}

fn monitor_popup_origin(monitor: &winit::monitor::MonitorHandle) -> (i32, i32) {
    let pos = monitor.position();
    let size = monitor.size();
    popup_origin(
        (pos.x, pos.y),
        (size.width, size.height),
        monitor.scale_factor(),
    )
}

/// Move the popup window to the top-right of the main display. Called every
/// time the popup is shown, not just at creation: when displays change (a
/// monitor plugged in or out, a resolution change), macOS moves the window to
/// keep it on screen, and it would otherwise stay wherever it was put.
/// Base attributes for the borderless, transparent overlay windows (popup and
/// center). They draw their own surface and shadow, so the system window
/// shadow is turned off: on macOS it outlines the window's opaque pixels, and
/// since macOS 26 it adds a glass rim around them.
fn overlay_attributes() -> WindowAttributes {
    let attrs = WindowAttributes::default();
    #[cfg(target_os = "macos")]
    let attrs = {
        use winit::platform::macos::WindowAttributesExtMacOS;
        attrs.with_has_shadow(false)
    };
    attrs
}

fn place_popup(window: &Window) {
    let Some(monitor) = window
        .primary_monitor()
        .or_else(|| window.current_monitor())
    else {
        return;
    };
    let (x, y) = monitor_popup_origin(&monitor);
    if window.outer_position().ok() != Some(PhysicalPosition::new(x, y)) {
        window.set_outer_position(PhysicalPosition::new(x, y));
    }
}

/// Smoothstep easing for the popup's hover-expand animation.
fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

struct App {
    event_proxy: EventLoopProxy<AppEvent>,
    config: Config,
    port: u16,

    // Windowing & rendering
    window: Option<Arc<Window>>,
    gpu: Option<GpuContext>,
    popup_surface: Option<WindowSurface>,
    // Shared gameui rendering host (one UiRenderer + glyph/image atlas for all
    // windows) and persistent per-window command buffers (cleared each frame so
    // their text-measure caches stay warm; also used for hit-test measurement).
    ui: Option<UiHost>,
    popup_layers: Option<LayerStack>,
    center_list: Option<DrawList>,

    // System tray
    tray: Option<TrayState>,

    // Notification state
    queue: NotificationQueue,
    store: SharedStore,

    // Notification center
    center: Option<center::CenterState>,

    // Settings window
    settings: Option<settings::SettingsWindow>,

    // Connection tracking
    connections: ConnectionMap,
    client_handles: Vec<client::ClientHandle>,

    // Embedded notification core — shared with the HTTP server (for
    // /notify, /ws, etc.) and the calendar service (for reminder
    // delivery). Held at the App level so we can spawn/restart the
    // calendar without taking the HTTP server down.
    core: CoreState,
    calendar_slot: CalendarHandleSlot,
    calendar: Option<CalendarService>,

    // Tokio runtime (owned, kept alive)
    _runtime: tokio::runtime::Runtime,

    // Config file watcher (owned, kept alive)
    _config_watcher: Option<RecommendedWatcher>,

    // Input state
    cursor_pos: (f64, f64),

    // Popup hover state for the topmost card's buttons (recomputed each frame).
    hovered_action: Option<usize>,
    dismiss_hovered: bool,

    // Dismiss animation: remaining cards slide up to new positions
    dismiss_anim_start: Option<Instant>,

    // Hover-expand animation (0.0 = collapsed, 1.0 = fully expanded)
    expand_t: f32,
    last_frame_time: Instant,

    // Track whether we need to redraw
    needs_redraw: bool,

    // Do Not Disturb: the setting, where it's saved, and whether it was on
    // the last time we looked (to notice a timed choice running out).
    dnd: Dnd,
    dnd_path: PathBuf,
    dnd_active: bool,

    // The calendar's next upcoming event, polled for the tray's "Next:" line.
    next_event: Option<UpcomingEvent>,

    // Something the tray shows changed; pushed once per event-loop turn.
    tray_dirty: bool,

    // Icons on disk, shared with the clients and the HTTP server, and
    // whether notifications changed since unused ones were last cleared.
    icons: IconCache,
    icons_dirty: bool,
    // Unused icons may be left on disk, and when they were last cleared
    // (`None`: not yet since starting).
    icons_unswept: bool,
    last_icon_sweep: Option<Instant>,
}

/// Outcome of routing an action click. `Coordinated` means a resolver
/// (a connected remote server or the embedded local core) took ownership and
/// will run the HTTP side-effect and publish a `Resolved`/`Expired` event; the
/// card updates when that arrives. `Local` means the caller must execute the
/// action itself (non-exclusive notifications, or an exclusive one whose
/// originating server has since disconnected).
enum ActionRoute {
    Coordinated,
    Local,
}

impl App {
    fn new(event_loop: &EventLoop<AppEvent>, port: u16) -> Self {
        let event_proxy = event_loop.create_proxy();

        // Create tokio runtime
        let runtime = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");

        // Load config
        let config_path = Config::path();
        let config = Config::load(&config_path).unwrap_or_default();
        info!("Config loaded from {:?}", config_path);

        let connections: ConnectionMap = Arc::new(tokio::sync::RwLock::new(HashMap::new()));

        // Load notification store
        let store: SharedStore = Arc::new(std::sync::RwLock::new(store::NotificationStore::load(
            store::NotificationStore::default_path(),
        )));
        let icons = IconCache::new(IconCache::default_dir());

        // Core with auth disabled (localhost only) — gives us the same
        // /notify, /notify/{id}/wait, /ws, /health, /openapi.* endpoints
        // the remote server exposes, with identical wait/maxWait behavior.
        // Owned at the App level so the calendar service can share it
        // across reloads without the HTTP server task also holding one.
        let core = CoreState::new("");
        let calendar_slot = CalendarHandleSlot::new();

        // Spawn the initial calendar service if the user already has one
        // configured. Later config changes reuse the same slot so routes
        // keep working while we swap services underneath.
        let calendar = if let Some(cal_cfg) = config.calendar.clone() {
            runtime.block_on(async {
                let svc = server::spawn_local_calendar(cal_cfg, core.clone(), port).await;
                if let Some(svc) = svc.as_ref() {
                    calendar_slot.set(Some(svc.handle()));
                }
                svc
            })
        } else {
            None
        };

        // Start HTTP server (uses EventLoopProxy to wake main thread).
        // The HTTP server mounts the calendar action router against the
        // shared slot, so reloads can swap handles without re-binding.
        let server_proxy = event_proxy.clone();
        let server_connections = connections.clone();
        let server_store = store.clone();
        runtime.spawn(server::run_server(
            port,
            server_proxy,
            server_connections,
            server_store,
            icons.clone(),
            core.clone(),
            calendar_slot.clone(),
        ));

        // Start WebSocket clients for each configured server
        let mut client_handles = Vec::new();
        for srv in config.servers.iter().filter(|s| connectable(s)) {
            client_handles.push(start_client(
                &runtime,
                srv,
                &config.name,
                &icons,
                &event_proxy,
            ));
        }

        // Watch config file for external changes
        let config_watcher = Self::start_config_watcher(&event_proxy);

        runtime.spawn(poll_next_event(calendar_slot.clone(), event_proxy.clone()));

        let dnd_path = Dnd::default_path();
        let dnd = Dnd::load(&dnd_path);
        let dnd_active = dnd.is_on(Utc::now());

        Self {
            event_proxy,
            config,
            port: DEFAULT_PORT,
            window: None,
            gpu: None,
            popup_surface: None,
            ui: None,
            popup_layers: None,
            center_list: None,
            tray: None,
            queue: NotificationQueue::new(),
            store,
            center: None,
            settings: None,
            connections,
            client_handles,
            core,
            calendar_slot,
            calendar,
            _runtime: runtime,
            _config_watcher: config_watcher,
            cursor_pos: (0.0, 0.0),
            hovered_action: None,
            dismiss_hovered: false,
            dismiss_anim_start: None,
            expand_t: 0.0,
            last_frame_time: Instant::now(),
            needs_redraw: false,
            dnd,
            dnd_path,
            dnd_active,
            next_event: None,
            tray_dirty: false,
            icons,
            icons_dirty: true,
            icons_unswept: true,
            last_icon_sweep: None,
        }
    }

    fn start_config_watcher(proxy: &EventLoopProxy<AppEvent>) -> Option<RecommendedWatcher> {
        let config_path = Config::path();
        let watch_dir = config_path.parent()?.to_path_buf();
        let config_filename = config_path.file_name().map(|f| f.to_os_string());

        let proxy = proxy.clone();
        let watcher_result =
            notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                if let Ok(event) = res {
                    // Only react to data modifications
                    if !matches!(
                        event.kind,
                        notify::EventKind::Modify(notify::event::ModifyKind::Data(_))
                    ) {
                        return;
                    }
                    // Check if any of the affected paths match our config file
                    let is_config = event
                        .paths
                        .iter()
                        .any(|p| p.file_name().map(|f| f.to_os_string()) == config_filename);
                    if is_config {
                        let _ = proxy.send_event(AppEvent::ConfigChanged);
                    }
                }
            });

        match watcher_result {
            Ok(mut watcher) => {
                if let Err(e) = watcher.watch(&watch_dir, notify::RecursiveMode::NonRecursive) {
                    tracing::warn!("Failed to watch config directory: {}", e);
                    return None;
                }
                info!("Watching config at {:?}", watch_dir);
                Some(watcher)
            }
            Err(e) => {
                tracing::warn!("Failed to create config watcher: {}", e);
                None
            }
        }
    }

    fn create_notification_window(&self, event_loop: &ActiveEventLoop) -> Arc<Window> {
        let monitor = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next());
        let (pos_x, pos_y) = monitor.as_ref().map_or((100, 100), monitor_popup_origin);

        let attrs = overlay_attributes()
            .with_title("cross-notifier")
            .with_inner_size(LogicalSize::new(NOTIFICATION_W, 120))
            .with_position(PhysicalPosition::new(pos_x, pos_y))
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_resizable(false)
            // Set this on the creation attributes so Linux compositors never map
            // an empty popup before a later `set_visible(false)` is processed.
            .with_visible(false);

        Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create notification window"),
        )
    }

    /// Show the popup window (toasts, or the ongoing indicator), unless Do Not
    /// Disturb is holding popups.
    fn show_popup_surface(&self) {
        if self.dnd_active {
            return;
        }
        if let Some(window) = &self.window {
            place_popup(window);
            window.set_visible(true);
            window.request_redraw();
        }
    }

    /// What the tray should show right now.
    ///
    /// The notification count (and the icon's dot) covers the center only:
    /// live popups are their own on-screen indicator, and once one expires
    /// without store_on_expire there is nothing in the center to find.
    fn tray_model(&self) -> tray::TrayModel {
        let connections = self.connections.clone();
        let servers = self._runtime.block_on(async {
            let map = connections.read().await;
            tray_servers(&self.config.servers, &map)
        });
        let now = Local::now();
        let horizon = self
            .config
            .calendar
            .as_ref()
            .map(|c| chrono::Duration::hours(i64::from(c.horizon_hours)));
        let next_reminder = self
            .next_event
            .as_ref()
            .zip(horizon)
            .filter(|(event, horizon)| {
                let now = now.with_timezone(&Utc);
                event.start > now && event.start <= now + *horizon
            })
            .map(|(event, _)| tray::next_reminder_label(&event.summary, event.start, now));
        tray::TrayModel {
            servers,
            notification_count: self.store.read().unwrap().count(),
            dnd: self.dnd.choice(now.with_timezone(&Utc)),
            dnd_label: self.dnd.tray_label(now),
            next_reminder,
            autostart: autostart::SUPPORTED.then(autostart::is_autostart_installed),
        }
    }

    /// Bring the tray up to date, if anything it shows changed.
    fn refresh_tray(&mut self) {
        if !std::mem::take(&mut self.tray_dirty) {
            return;
        }
        if let Some(tray) = &self.tray {
            tray.update(&self.tray_model());
        }
    }

    /// Whether Do Not Disturb is holding popups.
    fn dnd_on(&self) -> bool {
        self.dnd.is_on(Utc::now())
    }

    /// Set Do Not Disturb from the tray or the center's switch.
    fn set_dnd(&mut self, choice: DndChoice) {
        self.dnd = Dnd::new(choice, Local::now());
        self.dnd.save(&self.dnd_path);
        info!("Do not disturb: {:?}", choice);
        self.sync_dnd();
        // Even an unchanged choice: the tray's check marks need resetting.
        self.tray_dirty = true;
        self.needs_redraw = true;
    }

    /// React to Do Not Disturb turning on or off, by a choice or by a timed
    /// choice running out. Turning on moves the toasts on screen into the
    /// center; turning off brings back only the ongoing indicator, not the
    /// notifications that arrived meanwhile.
    fn sync_dnd(&mut self) {
        let on = self.dnd_on();
        if on == self.dnd_active {
            return;
        }
        self.dnd_active = on;
        self.tray_dirty = true;
        self.needs_redraw = true;
        if on {
            self.hold_popups();
        } else if self.store.read().unwrap().ongoing_count() > 0 {
            self.show_popup_surface();
        }
    }

    /// Move every toast on screen into the center and hide the popup window.
    fn hold_popups(&mut self) {
        for notification in self.queue.drain() {
            // Ongoing notifications are already in the store.
            let ongoing = notification.payload.lifecycle
                == Some(cross_notifier_core::NotificationLifecycle::Ongoing)
                && !notification.payload.id.is_empty();
            if !ongoing {
                self.store_arrivals(&notification);
            }
        }
        self.expand_t = 0.0;
        self.hovered_action = None;
        self.dismiss_hovered = false;
        self.dismiss_anim_start = None;
        if let Some(window) = &self.window {
            window.set_visible(false);
        }
        if let Some(center) = &self.center {
            center.window.request_redraw();
        }
    }

    /// Store every arrival folded into a toast in the center, each with the
    /// time it arrived.
    fn store_arrivals(&self, notification: &notification::Notification) {
        // Another client resolved it: there is nothing left to act on.
        if notification.resolved.is_some() {
            return;
        }
        let mut store = self.store.write().unwrap();
        for (payload, arrived_at) in notification.arrivals() {
            store.add_from_origin(
                payload.clone(),
                notification.server_key.clone(),
                notification.server_label.clone(),
                arrived_at,
            );
        }
    }

    /// Keep in the center the earlier arrivals of toast `queue_id` that its
    /// just-completed action leaves undone (their actions differ), when the
    /// toast would have stored them on expiry.
    fn store_undone_arrivals(&self, queue_id: i64) {
        let Some(toast) = self.queue.get(queue_id) else {
            return;
        };
        if !toast.payload.store_on_expire || toast.payload.lifecycle.is_some() {
            return;
        }
        let mut store = self.store.write().unwrap();
        for arrival in toast.undone_by_action() {
            store.add_from_origin(
                arrival.payload.clone(),
                toast.server_key.clone(),
                toast.server_label.clone(),
                arrival.created_at,
            );
        }
    }

    /// Clear every notification in the center.
    fn clear_all(&mut self) {
        self.store.write().unwrap().clear();
        self.tray_dirty = true;
        self.needs_redraw = true;
    }

    /// Replace the client for each configured server whose URL `matches`
    /// with a fresh one, so it connects now instead of after its backoff.
    fn reconnect_servers(&mut self, matches: impl Fn(&str) -> bool) {
        let servers: Vec<config::Server> = self
            .config
            .servers
            .iter()
            .filter(|s| matches(&s.url) && connectable(s))
            .cloned()
            .collect();
        if servers.is_empty() {
            return;
        }
        let connections = self.connections.clone();
        for srv in servers {
            // Dropping the old handle aborts its task.
            self.client_handles.retain(|h| !h.matches_server(&srv.url));
            self._runtime.block_on(async {
                let mut map = connections.write().await;
                let entry = map.entry(srv.url.clone()).or_default();
                entry.connected = false;
                entry.last_error = None;
                entry.server_calendars.clear();
            });
            let handle = self.start_client(&srv);
            self.client_handles.push(handle);
            info!("Reconnecting {}", srv.url);
        }
        self.tray_dirty = true;
    }

    fn start_client(&self, srv: &config::Server) -> client::ClientHandle {
        start_client(
            &self._runtime,
            srv,
            &self.config.name,
            &self.icons,
            &self.event_proxy,
        )
    }

    fn handle_notification(
        &mut self,
        server_key: String,
        server_label: String,
        payload: NotificationPayload,
    ) {
        info!(
            "Notification from {}: {} - {}",
            server_label, payload.title, payload.message
        );
        // Its icon was just written or refreshed in the cache; whatever
        // happens to the notification, check later whether it is still used.
        self.icons_dirty |= !payload.icon_id.is_empty();

        use cross_notifier_core::NotificationLifecycle;
        if payload.lifecycle == Some(NotificationLifecycle::Resolved) && !payload.id.is_empty() {
            self.resolve_ongoing_notification(&server_key, &payload.id);
            return;
        }

        let is_ongoing =
            payload.lifecycle == Some(NotificationLifecycle::Ongoing) && !payload.id.is_empty();
        let renotify_minutes = self.config.ongoing_renotify_minutes.max(1);
        let renotify_after = chrono::Duration::minutes(renotify_minutes as i64);
        let mut renotify_due = false;
        if is_ongoing
            && self
                .store
                .read()
                .unwrap()
                .has_ongoing(&server_key, &payload.id)
        {
            let updated = self.queue.update_by_key(
                &server_key,
                &payload.id,
                server_label.clone(),
                payload.clone(),
            );
            // The update may carry a different icon.
            if let Some(id) = updated {
                self.load_popup_icon(id);
            }
            let queue_updated = updated.is_some();
            let upsert = self.store.write().unwrap().upsert_ongoing(
                payload.clone(),
                server_key.clone(),
                server_label.clone(),
                Utc::now(),
                renotify_after,
                false,
            );
            self.tray_dirty = true;
            self.show_popup_surface();
            self.needs_redraw = true;
            if !upsert.should_notify || queue_updated {
                return;
            }
            renotify_due = true;
            info!(
                "Re-notifying ongoing alert {} after {} minutes",
                payload.id, renotify_minutes
            );
        }

        // Rule matching
        let (sound_name, action) =
            match rules::match_rule(&payload, &server_label, &self.config.rules) {
                Some(m) => (m.sound.to_string(), m.action.clone()),
                None => (String::new(), config::RuleAction::Normal),
            };

        // Dismiss: discard entirely
        if action == config::RuleAction::Dismiss {
            info!(
                "Rule dismissed notification: {} - {}",
                payload.title, payload.message
            );
            if renotify_due {
                self.store
                    .write()
                    .unwrap()
                    .remove_by_key(&server_key, &payload.id);
            }
            return;
        }

        // Silent, or held by Do Not Disturb: store to center only, no popup
        // or sound.
        if action == config::RuleAction::Silent || self.dnd_active {
            if self.dnd_active {
                info!(
                    "Do not disturb held notification: {} - {}",
                    payload.title, payload.message
                );
            } else {
                info!(
                    "Rule silenced notification: {} - {}",
                    payload.title, payload.message
                );
            }
            if is_ongoing {
                self.store.write().unwrap().upsert_ongoing(
                    payload,
                    server_key,
                    server_label,
                    Utc::now(),
                    renotify_after,
                    false,
                );
            } else {
                self.store.write().unwrap().add_from_origin(
                    payload,
                    server_key,
                    server_label,
                    Utc::now(),
                );
            }
            self.tray_dirty = true;
            if is_ongoing {
                self.show_popup_surface();
            }
            self.needs_redraw = true;
            return;
        }

        // Normal action — play sound if specified
        if !sound_name.is_empty() && sound_name != "none" {
            sound::play_sound(&sound_name);
        }

        // If center is open, send directly to store (no popup)
        if self.center.is_some() && !renotify_due {
            if is_ongoing {
                self.store.write().unwrap().upsert_ongoing(
                    payload,
                    server_key,
                    server_label,
                    Utc::now(),
                    renotify_after,
                    false,
                );
            } else {
                self.store.write().unwrap().add_from_origin(
                    payload,
                    server_key,
                    server_label,
                    Utc::now(),
                );
            }
            self.tray_dirty = true;
            if is_ongoing {
                self.show_popup_surface();
            }
            self.needs_redraw = true;
            return;
        }

        if is_ongoing {
            self.store.write().unwrap().upsert_ongoing(
                payload.clone(),
                server_key.clone(),
                server_label.clone(),
                Utc::now(),
                renotify_after,
                true,
            );
        }
        // A repeat of a toast still on screen bumps its count instead of
        // stacking another, and keeps the toast's icon (it has the same one).
        if let Some(id) = self.queue.find_repeat(&server_key, &payload) {
            self.queue.bump_repeat(id, server_label, payload);
            self.needs_redraw = true;
            self.tray_dirty = true;
            self.show_popup_surface();
            return;
        }

        let id = self.queue.add(server_key, server_label, payload);
        self.load_popup_icon(id);

        self.needs_redraw = true;
        self.tray_dirty = true;

        // Show for either popup cards or the ongoing-center indicator.
        if !self.queue.is_empty() || self.store.read().unwrap().ongoing_count() > 0 {
            self.show_popup_surface();
        }
    }

    fn resolve_ongoing_notification(&mut self, server_key: &str, server_id: &str) {
        let had_more = self.queue.len() > 1;
        if self.queue.remove_by_key(server_key, server_id).is_some()
            && had_more
            && !self.queue.is_empty()
        {
            self.dismiss_anim_start = Some(Instant::now());
        }
        self.store
            .write()
            .unwrap()
            .remove_by_key(server_key, server_id);
        self.tray_dirty = true;
        self.needs_redraw = true;
    }

    fn handle_click(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let (cx, cy) = self.cursor_pos;

        enum ClickHit {
            Dismiss(i64),
            Action(i64, usize),
            None,
        }

        // Only the topmost card is interactive.
        let hit = {
            let list = match &mut self.popup_layers {
                Some(layers) => layers.base_mut(),
                None => return,
            };
            let theme = &self.ui.as_ref().unwrap().theme;
            let first = &self.queue.visible()[0];
            let id = first.id;
            let view = card::CardView::popup(first);
            let ongoing_count = self.store.read().unwrap().ongoing_count();
            let rect =
                card::popup_front_rect(list, theme, &view, ongoing_count, ease(self.expand_t));
            let (cx, cy) = (cx as f32, cy as f32);

            if !rect.contains(cx, cy) {
                ClickHit::None
            } else if view.closable() && card::close_rect(theme, rect).contains(cx, cy) {
                // Every card dismisses through its × key (shown on hover)…
                ClickHit::Dismiss(id)
            } else if let Some(idx) = card::action_rects(list, theme, &view, rect)
                .iter()
                .position(|r| r.contains(cx, cy))
            {
                // …fires an action through its keys…
                ClickHit::Action(id, idx)
            } else if view.body_click_dismisses() {
                // …and, with nothing to act on, dismisses on a body click.
                ClickHit::Dismiss(id)
            } else {
                ClickHit::None
            }
        };

        match hit {
            ClickHit::Dismiss(id) => self.dismiss_notification(id),
            ClickHit::Action(id, idx) => self.handle_popup_action(id, idx),
            ClickHit::None => {}
        }
    }

    /// Remove a popup notification by id and refresh UI state.
    fn dismiss_notification(&mut self, id: i64) {
        let had_more = self.queue.visible().len() > 1;
        if self.queue.dismiss(id).is_none() {
            return;
        }
        info!("Dismissed notification {}", id);
        self.expand_t = 0.0; // reset expand for new topmost
        self.hovered_action = None;
        self.dismiss_hovered = false;
        if had_more && !self.queue.is_empty() {
            self.dismiss_anim_start = Some(Instant::now());
        }
        self.needs_redraw = true;
        self.tray_dirty = true;
    }

    /// Handle a click on a popup action button. For exclusive notifications
    /// from a connected server, resolve server-side over the WebSocket;
    /// otherwise execute the action locally (mirrors the Go `handleActionClick`).
    fn handle_popup_action(&mut self, queue_id: i64, idx: usize) {
        let (exclusive, server_id, server_key, action) = {
            let n = match self.queue.get_mut(queue_id) {
                Some(n) => n,
                None => return,
            };
            let action = match n.payload.actions.get(idx) {
                Some(a) => a.clone(),
                None => return,
            };
            // One action at a time: while one runs, the others wait (their
            // keys are drawn disabled).
            if n.action_states
                .contains(&notification::ActionState::Loading)
            {
                return;
            }
            if let Some(s) = n.action_states.get_mut(idx) {
                *s = notification::ActionState::Loading;
            }
            (
                n.payload.exclusive,
                n.server_id.clone(),
                n.server_key.clone(),
                action,
            )
        };
        self.needs_redraw = true;

        match self.route_action(exclusive, &server_id, &server_key, &action, idx) {
            ActionRoute::Coordinated => {}
            ActionRoute::Local => self.run_popup_action_local(queue_id, idx),
        }
    }

    /// Decide how an exclusive notification's action click is resolved and, for
    /// coordinated cases, kick that off. Shared by popup and center surfaces.
    fn route_action(
        &self,
        exclusive: bool,
        server_id: &str,
        server_key: &str,
        action: &notification::Action,
        action_index: usize,
    ) -> ActionRoute {
        if !exclusive || server_id.is_empty() {
            return ActionRoute::Local;
        }

        if let Some(handle) = self
            .client_handles
            .iter()
            .find(|h| h.matches_server(server_key))
        {
            if handle.try_send_action(server_id, action_index) {
                if action.open {
                    let _ = open::that(&action.url);
                }
                info!(
                    "Sent action {} for exclusive notification {} to {}",
                    action_index, server_id, server_key
                );
                return ActionRoute::Coordinated;
            }
            // The send raced a disconnect; fall back to local execution.
            return ActionRoute::Local;
        }

        // Exclusive originating from the embedded local core: resolve in-process
        // so a blocking `/notify` request returns the chosen action.
        if server_key == server::LOCAL_SERVER_KEY {
            if action.open {
                let _ = open::that(&action.url);
            }
            let core = self.core.clone();
            let msg = CoreActionMessage {
                notification_id: server_id.to_string(),
                action_index,
            };
            self._runtime.spawn(async move {
                core.handle_action(server::LOCAL_SERVER_LABEL, msg).await;
            });
            info!(
                "Resolved exclusive notification {} locally via core",
                server_id
            );
            return ActionRoute::Coordinated;
        }

        // Exclusive, but the originating server is gone: best-effort local run.
        ActionRoute::Local
    }

    /// Execute a popup action locally (open URL or HTTP request), off the main
    /// thread. Reports completion via `AppEvent::PopupActionResult`.
    fn run_popup_action_local(&mut self, queue_id: i64, idx: usize) {
        let action = {
            let n = match self.queue.get_mut(queue_id) {
                Some(n) => n,
                None => return,
            };
            match n.payload.actions.get(idx) {
                Some(a) => a.clone(),
                None => return,
            }
        };

        info!("Executing popup action '{}' locally", action.label);

        if action.open {
            let _ = open::that(&action.url);
            self.dismiss_notification(queue_id);
            return;
        }
        if action.url.is_empty() {
            // Nothing to run; clear the in-flight state.
            if let Some(n) = self.queue.get_mut(queue_id)
                && let Some(s) = n.action_states.get_mut(idx)
            {
                *s = notification::ActionState::Idle;
            }
            self.needs_redraw = true;
            return;
        }

        let url = action.url.clone();
        let method = if action.method.is_empty() {
            "GET".to_string()
        } else {
            action.method.clone()
        };
        let headers = action.headers.clone();
        let body = action.body.clone();
        let proxy = self.event_proxy.clone();

        self._runtime.spawn(async move {
            let success = send_http_action(url, method, headers, body).await.is_ok();
            let _ = proxy.send_event(AppEvent::PopupActionResult {
                queue_id,
                action_idx: idx,
                success,
            });
        });
    }

    /// Show toast `notification_id` with the icon its payload names in the
    /// cache, or with none. The icon was read from its source when the
    /// notification arrived (`IconCache::resolve`); this only loads the
    /// small cached PNG.
    fn load_popup_icon(&mut self, notification_id: i64) {
        let Some(icon_id) = self
            .queue
            .get(notification_id)
            .map(|n| n.payload.icon_id.clone())
        else {
            return;
        };
        let backing = self
            .ui
            .as_mut()
            .and_then(|ui| ui.icon(&self.icons, &icon_id));
        if let Some(notification) = self.queue.get_mut(notification_id) {
            notification.icon = backing;
        }
    }

    /// Ids of every cached icon a toast or a stored notification uses.
    fn icons_in_use(&self) -> HashSet<String> {
        let mut keep: HashSet<String> = self
            .store
            .read()
            .unwrap()
            .list()
            .iter()
            .map(|n| n.payload.icon_id.clone())
            .collect();
        for toast in self.queue.visible() {
            keep.extend(toast.arrivals().map(|(p, _)| p.icon_id.clone()));
        }
        keep.remove("");
        keep
    }

    /// After notifications changed, drop icons none uses any more: from the
    /// atlas straight away, and from disk at most once per
    /// [`icon::SWEEP_GRACE`] (files newer than that are kept anyway, since
    /// their notification may still be on its way here).
    fn sweep_icons(&mut self) {
        let mut keep = None;
        if std::mem::take(&mut self.icons_dirty) {
            let in_use = self.icons_in_use();
            if let Some(ui) = self.ui.as_mut() {
                ui.retain_icons(&in_use);
            }
            keep = Some(in_use);
            self.icons_unswept = true;
        }
        let due = self
            .last_icon_sweep
            .is_none_or(|at| at.elapsed() >= icon::SWEEP_GRACE);
        if !self.icons_unswept || !due {
            return;
        }
        self.icons_unswept = false;
        self.last_icon_sweep = Some(Instant::now());
        let keep = keep.unwrap_or_else(|| self.icons_in_use());
        let icons = self.icons.clone();
        self._runtime.spawn_blocking(move || {
            let removed = icons.sweep(&keep, icon::SWEEP_GRACE);
            if removed > 0 {
                info!("Removed {} unused icons", removed);
            }
        });
    }

    fn open_center(&mut self, event_loop: &ActiveEventLoop) {
        if self.center.is_some() {
            return; // Already open
        }
        let gpu = match &self.gpu {
            Some(g) => g,
            None => return,
        };

        // Position at right edge of screen
        let monitor = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next());

        // The window is the panel plus a transparent margin on its left, top
        // and bottom for the drop shadow; the panel itself keeps its place:
        // flush right, below the menu bar, clear of the dock.
        let center_w = center::CENTER_WINDOW_W as u32;
        let margin = f64::from(center::CENTER_MARGIN);
        let (pos_x, pos_y, height) = if let Some(mon) = &monitor {
            let size = mon.size();
            let pos = mon.position();
            let scale = mon.scale_factor();
            let phys_w = (center_w as f64 * scale) as i32;
            let panel_h = ((size.height as f64 / scale) as u32)
                .saturating_sub(80)
                .min(700); // Leave room for dock (logical)
            (
                pos.x + size.width as i32 - phys_w,
                pos.y + ((40.0 - margin) * scale) as i32, // Below menu bar on macOS
                panel_h + (margin * 2.0) as u32,
            )
        } else {
            (100, 100, 500 + (margin * 2.0) as u32)
        };

        let attrs = overlay_attributes()
            .with_title("Notifications")
            .with_inner_size(LogicalSize::new(center_w, height))
            .with_position(PhysicalPosition::new(pos_x, pos_y))
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_resizable(false);

        let window = event_loop
            .create_window(attrs)
            .expect("Failed to create center window");
        let window = Arc::new(window);

        let surface = gpu
            .create_surface(window.clone())
            .expect("Failed to create center surface");

        let mut center = center::CenterState::new(window.clone(), surface);

        // Register existing stored-notification icons into the shared atlas.
        if let Some(ui) = self.ui.as_mut() {
            center.ensure_icons(&self.store, ui, &self.icons);
        }

        // Focus the window so Focused(false) fires on click-away
        window.focus_window();

        self.center = Some(center);
        info!("Notification center opened");
    }

    fn close_center(&mut self) {
        if let Some(center) = &mut self.center {
            center.start_closing();
        }
    }

    fn toggle_center(&mut self, event_loop: &ActiveEventLoop) {
        if self.center.is_some() {
            self.close_center();
        } else {
            self.open_center(event_loop);
        }
    }

    fn render_center(&mut self) {
        // Must take center out to avoid borrow conflicts with gpu/ui/list/store.
        let mut center = match self.center.take() {
            Some(c) => c,
            None => return,
        };

        let (gpu, ui, list) = match (&self.gpu, &mut self.ui, &mut self.center_list) {
            (Some(g), Some(u), Some(l)) => (g, u, l),
            _ => {
                self.center = Some(center);
                return;
            }
        };

        // Delta time is center-local: popup redraws must not consume the center's
        // animation interval or make expansion speed depend on another window.
        let dt = center.frame_dt();

        // Keep the shared atlas in sync with the store, then build the frame.
        center.ensure_icons(&self.store, ui, &self.icons);
        center.prune_icons(&self.store);

        let theme = ui.theme.clone();
        list.clear();
        center.build(list, &theme, &self.store, self.dnd_active, dt);

        let scale = center.window.scale_factor() as f32;
        ui::render_surface(ui, gpu, &center.surface, scale, [0.0; 4], list);

        // Check if fully closed
        if center.is_fully_closed() {
            info!("Notification center closed");
            // Don't put it back — drop it
        } else {
            self.center = Some(center);
        }
    }

    fn handle_center_click(&mut self) {
        let click = {
            let center = match &self.center {
                Some(c) => c,
                None => return,
            };
            center.on_click()
        };

        if let Some(click) = click {
            match click {
                center::CenterClick::Close => {
                    self.close_center();
                }
                center::CenterClick::ClearAll => self.clear_all(),
                center::CenterClick::ToggleDnd => self.set_dnd(if self.dnd_active {
                    DndChoice::Off
                } else {
                    DndChoice::UntilTurnedOff
                }),
                center::CenterClick::Action(id, idx) => {
                    self.execute_action(id, idx);
                }
                center::CenterClick::Dismiss(ids) => {
                    self.store.write().unwrap().remove_many(&ids);
                    self.tray_dirty = true;
                    self.needs_redraw = true;
                }
                center::CenterClick::ToggleGroup(key) => {
                    if let Some(center) = &mut self.center {
                        center.toggle_group(key);
                    }
                    self.needs_redraw = true;
                }
            }
        }
    }

    /// Execute an action clicked in the notification center. Exclusive
    /// notifications from a connected server resolve server-side (so the
    /// server's long-poll completes and every client clears); everything else
    /// runs locally. Mirrors the popup path in `handle_popup_action`.
    fn execute_action(&mut self, store_id: i64, action_idx: usize) {
        let (action, exclusive, server_id, server_key, done) = {
            let store = self.store.read().unwrap();
            let notif = match store.get(store_id) {
                Some(n) => n,
                None => return,
            };
            // The server closed the response window; the actions are gone.
            if notif.timed_out {
                return;
            }
            let action = match notif.payload.actions.get(action_idx) {
                Some(a) => a.clone(),
                None => return,
            };
            (
                action,
                notif.payload.exclusive,
                notif.payload.id.clone(),
                notif.server_key.clone(),
                // Repeats carrying the same actions are done along with it.
                repeats::completed_with(store.list(), store_id),
            )
        };

        info!(
            "Executing action '{}' on notification {}",
            action.label, store_id
        );

        // Exclusive notifications resolve through a coordinator (remote server
        // or local core); the `Resolved` broadcast then removes the stored copy.
        if let ActionRoute::Coordinated =
            self.route_action(exclusive, &server_id, &server_key, &action, action_idx)
        {
            return;
        }

        if action.open {
            // Open URL in browser, then dismiss.
            let _ = open::that(&action.url);
            self.store.write().unwrap().remove_many(&done);
            self.tray_dirty = true;
            self.needs_redraw = true;
            return;
        }
        if action.url.is_empty() {
            return;
        }

        let url = action.url.clone();
        let method = if action.method.is_empty() {
            "GET".to_string()
        } else {
            action.method.clone()
        };
        let headers = action.headers.clone();
        let body = action.body.clone();
        let store = self.store.clone();
        let proxy = self.event_proxy.clone();

        // Clear any prior failure flag so a retry resets the button, then
        // repaint the center to reflect it.
        self.store
            .write()
            .unwrap()
            .set_action_errored(store_id, action_idx, false);
        let _ = self.event_proxy.send_event(AppEvent::CenterDirty);

        self._runtime.spawn(async move {
            match send_http_action(url, method, headers, body).await {
                Ok(()) => {
                    store.write().unwrap().remove_many(&done);
                    let _ = proxy.send_event(AppEvent::CenterDirty);
                }
                Err(e) => {
                    tracing::warn!("Action failed for notification {}: {}", store_id, e);
                    // Flag the button red instead of failing silently.
                    store
                        .write()
                        .unwrap()
                        .set_action_errored(store_id, action_idx, true);
                    let _ = proxy.send_event(AppEvent::CenterDirty);
                }
            }
        });
    }

    fn handle_popup_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let (Some(gpu), Some(surface)) = (&self.gpu, &mut self.popup_surface) {
                    surface.resize(gpu, size.width, size.height);
                }
                self.needs_redraw = true;
            }
            WindowEvent::RedrawRequested => {
                self.render_popup();
            }
            WindowEvent::CursorMoved { position, .. } => {
                // Card geometry is in logical pixels; convert so hit-testing is
                // correct on HiDPI (macOS) as well as scale-1 displays.
                let scale = self
                    .window
                    .as_ref()
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                self.cursor_pos = ui::logical_cursor((position.x, position.y), scale);
                if !self.queue.is_empty() {
                    self.needs_redraw = true;
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_pos = (-1.0, -1.0);
                if !self.queue.is_empty() {
                    self.needs_redraw = true;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_click();
            }
            _ => {}
        }
    }

    fn handle_center_window_event(&mut self, _event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.close_center();
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &self.gpu
                    && let Some(center) = &mut self.center
                {
                    center.surface.resize(gpu, size.width, size.height);
                }
                self.needs_redraw = true;
            }
            WindowEvent::RedrawRequested => {
                self.render_center();
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(center) = &mut self.center {
                    let scale = center.window.scale_factor();
                    let (lx, ly) = ui::logical_cursor((position.x, position.y), scale);
                    center.on_cursor_moved(lx, ly);
                }
                self.needs_redraw = true;
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(center) = &mut self.center {
                    center.on_cursor_left();
                }
                self.needs_redraw = true;
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_center_click();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y,
                    winit::event::MouseScrollDelta::PixelDelta(pos) => pos.y as f32 / 28.0,
                };
                if let Some(center) = &mut self.center {
                    center.on_scroll(dy);
                }
                self.needs_redraw = true;
            }
            WindowEvent::Focused(false)
                if self
                    .center
                    .as_ref()
                    .is_some_and(|c| c.should_close_on_focus_loss()) =>
            {
                self.close_center();
            }
            _ => {}
        }
    }

    // ── Settings window ────────────────────────────────────────────────

    fn open_settings(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(settings) = &self.settings {
            settings.window.focus_window();
            return;
        }

        let (gpu, host) = match (&self.gpu, &self.ui) {
            (Some(g), Some(h)) => (g, h),
            _ => return,
        };

        let settings = settings::SettingsWindow::new(
            event_loop,
            gpu,
            host,
            &self.config,
            self.connections.clone(),
            self.event_proxy.clone(),
        );

        self.settings = Some(settings);
        if let Some(settings) = &self.settings {
            // Bring it to the front. cross-notifier is a menu-bar app, so it
            // usually isn't the active app; without this the new window
            // opens behind whatever the user is working in.
            settings.window.focus_window();
            // Paint the first frame (don't rely on the platform's initial expose).
            settings.window.request_redraw();
        }
        info!("Settings window opened");
    }

    fn handle_settings_window_event(&mut self, event: WindowEvent) {
        // Feed the event into the gameui InputState; returns whether it changed
        // input (so we know to schedule a redraw for hover/focus updates).
        let consumed = if let Some(settings) = &mut self.settings {
            settings.on_window_event(&event)
        } else {
            return;
        };

        match &event {
            WindowEvent::CloseRequested => self.close_settings(),
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &self.gpu
                    && let Some(settings) = &mut self.settings
                {
                    settings.surface.resize(gpu, size.width, size.height);
                    settings.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                // Render with the shared UiHost (renderer + atlas) plus the
                // window's own state/input/theme/layers. Changes save on
                // their own a moment later (see `about_to_wait`).
                if let (Some(gpu), Some(host), Some(settings)) =
                    (&self.gpu, &mut self.ui, &mut self.settings)
                {
                    settings.render(host, gpu);
                }
                if self.settings.as_ref().is_some_and(|s| s.wants_close()) {
                    self.close_settings();
                }
            }
            _ => {
                // Any input that changed state → repaint so hover/focus/caret
                // reflect it (there's no continuous animation loop).
                if consumed && let Some(settings) = &self.settings {
                    settings.window.request_redraw();
                }
            }
        }
    }

    /// Close the settings window, saving what it hasn't saved yet.
    fn close_settings(&mut self) {
        let Some(mut settings) = self.settings.take() else {
            return;
        };
        if let Some(config) = settings.take_save() {
            self.save_and_apply_config(config);
        }
        info!("Settings window closed");
    }

    fn save_and_apply_config(&mut self, new_config: Config) {
        let config_path = Config::path();
        if let Err(e) = new_config.save(&config_path) {
            tracing::error!("Failed to save config: {}", e);
        }
        info!("Configuration saved to {:?}", config_path);
        self.apply_config(new_config);
    }

    fn apply_config(&mut self, new_config: Config) {
        // Labels, the calendar look-ahead and Start at Login may all change.
        self.tray_dirty = true;
        // Check if servers changed
        let servers_changed =
            self.config.servers != new_config.servers || self.config.name != new_config.name;
        let calendar_changed = self.config.calendar != new_config.calendar;
        let tray_style_changed = self.config.tray_icon_style != new_config.tray_icon_style;

        self.config = new_config;

        if tray_style_changed && let Some(tray) = &self.tray {
            tray.set_theme_override(self.config.tray_icon_style);
        }

        if calendar_changed {
            self.reload_calendar();
        }

        if servers_changed {
            // Drop old clients
            self.client_handles.clear();

            // Spawn new clients. A server whose address can't be used
            // stays in the config so it can be fixed, but isn't connected.
            let handles: Vec<_> = self
                .config
                .servers
                .iter()
                .filter(|s| connectable(s))
                .map(|srv| self.start_client(srv))
                .collect();
            self.client_handles.extend(handles);

            info!("Reconnected {} servers", self.config.servers.len());
            self.tray_dirty = true;
        }
    }

    /// Replace the running calendar service with one built from the
    /// current config. Called after the user saves new calendar settings
    /// (or the on-disk config file changes). Shuts the old service down
    /// cleanly before starting the replacement so they don't race on the
    /// shared state file.
    fn reload_calendar(&mut self) {
        let cfg = self.config.calendar.clone();
        let core = self.core.clone();
        let slot = self.calendar_slot.clone();
        let port = self.port;

        // Take the existing service out before spawning the new one so we
        // don't hold two services for the same state file at once.
        let old = self.calendar.take();
        slot.set(None);

        let new_svc = self._runtime.block_on(async move {
            if let Some(svc) = old {
                svc.shutdown().await;
            }
            match cfg {
                Some(cal_cfg) => server::spawn_local_calendar(cal_cfg, core, port).await,
                None => None,
            }
        });

        if let Some(svc) = new_svc.as_ref() {
            slot.set(Some(svc.handle()));
            info!("Calendar service reloaded");
        } else {
            info!("Calendar service stopped");
        }
        self.calendar = new_svc;
    }

    fn render_popup(&mut self) {
        if self.gpu.is_none()
            || self.popup_surface.is_none()
            || self.ui.is_none()
            || self.popup_layers.is_none()
        {
            return;
        }
        // Cheap clone of the shared theme so the draw loop doesn't borrow
        // `self.ui` while `self.popup_layers` is borrowed for measurement.
        let theme = self.ui.as_ref().unwrap().theme.clone();

        // Delta time for animations
        let now = Instant::now();
        let dt = (now - self.last_frame_time).as_secs_f32().min(0.1);
        self.last_frame_time = now;

        let ongoing_count = self.store.read().unwrap().ongoing_count();
        let cursor = (self.cursor_pos.0 as f32, self.cursor_pos.1 as f32);
        let (cx, cy) = cursor;

        // Hover-expand animation: compute hover, animate expand_t, sync expanded flag
        let topmost_hovered;
        if !self.queue.is_empty() {
            let list = self.popup_layers.as_mut().unwrap().base_mut();
            let first = &self.queue.visible()[0];
            let first_id = first.id;
            let view = card::CardView::popup(first);

            // The whole card, action row included, counts as hovered.
            let rect =
                card::popup_front_rect(list, &theme, &view, ongoing_count, ease(self.expand_t));
            topmost_hovered = rect.contains(cx, cy);

            // Animate expand_t towards target
            let overflows = card::message_overflows(list, &theme, &view, rect.width);
            let expand_target = if topmost_hovered && overflows {
                1.0
            } else {
                0.0
            };
            const EXPAND_SPEED: f32 = 6.0; // ~170ms full transition
            if self.expand_t < expand_target {
                self.expand_t = (self.expand_t + EXPAND_SPEED * dt).min(1.0);
                self.needs_redraw = true;
            } else if self.expand_t > expand_target {
                self.expand_t = (self.expand_t - EXPAND_SPEED * dt).max(0.0);
                self.needs_redraw = true;
            }

            // Track which of the topmost card's controls is under the cursor.
            // The widgets read hover from the cursor themselves; this only
            // decides whether a cursor move needs a redraw.
            let dismiss_hovered = topmost_hovered
                && view.closable()
                && card::close_rect(&theme, rect).contains(cx, cy);
            let hovered_action = if dismiss_hovered {
                None
            } else {
                card::action_rects(list, &theme, &view, rect)
                    .iter()
                    .position(|r| r.contains(cx, cy))
            };
            if self.hovered_action != hovered_action || self.dismiss_hovered != dismiss_hovered {
                self.needs_redraw = true;
            }
            self.hovered_action = hovered_action;
            self.dismiss_hovered = dismiss_hovered;

            // A running action's busy dots animate.
            if view
                .actions
                .iter()
                .any(|a| a.state == Some(notification::ActionState::Loading))
            {
                self.needs_redraw = true;
            }

            // Sync expanded flag so is_expired() respects hover-expand
            if let Some(n) = self.queue.get_mut(first_id) {
                n.expanded = self.expand_t > 0.0;
            }
        } else {
            topmost_hovered = false;
            self.expand_t = 0.0;
            self.hovered_action = None;
            self.dismiss_hovered = false;
        }

        // Prune expired notifications (respects expanded flag set above)
        let had_notifications = !self.queue.is_empty();
        let expired = self.queue.prune_expired();
        // Move store-on-expire entries into the center *before* refreshing
        // the tray so the dot reflects the post-prune store count.
        for expired_notif in &expired {
            if expired_notif.payload.store_on_expire && expired_notif.payload.lifecycle.is_none() {
                self.store_arrivals(expired_notif);
            }
        }
        if !expired.is_empty() {
            if had_notifications && !self.queue.is_empty() {
                self.dismiss_anim_start = Some(Instant::now());
            }
            self.tray_dirty = true;
        }

        // Keep the small ongoing-center indicator visible even between popups,
        // unless Do Not Disturb is holding popups.
        if self.queue.is_empty() && (ongoing_count == 0 || self.dnd_active) {
            if let Some(window) = &self.window {
                window.set_visible(false);
            }
            return;
        }

        // Eased expand_t for rendering
        let eased_expand = ease(self.expand_t);

        // Dismiss animation progress (0.0 = just dismissed, 1.0 = settled)
        const DISMISS_DURATION: f32 = 0.2; // seconds
        let anim_t = if let Some(start) = self.dismiss_anim_start {
            let elapsed = start.elapsed().as_secs_f32();
            if elapsed >= DISMISS_DURATION {
                self.dismiss_anim_start = None;
                1.0
            } else {
                let t = elapsed / DISMISS_DURATION;
                // Ease-out: 1 - (1-t)^2
                1.0 - (1.0 - t) * (1.0 - t)
            }
        } else {
            1.0
        };
        if anim_t < 1.0 {
            self.needs_redraw = true;
        }

        // Build the same deterministic layered frame used by layout and screenshot tests.
        let layers = self.popup_layers.as_mut().unwrap();
        let target_h = card::build_popup_frame(
            layers,
            &theme,
            self.queue.visible(),
            ongoing_count,
            topmost_hovered,
            eased_expand,
            anim_t,
            cursor,
        );

        // Resize window to fit content.
        if let Some(window) = &self.window {
            let current = window.inner_size();
            let target_h_u32 = target_h.ceil() as u32;
            if current.height != target_h_u32 || current.width != NOTIFICATION_W {
                let _ = window.request_inner_size(LogicalSize::new(NOTIFICATION_W, target_h_u32));
            }
        }

        // ---- Present (transparent clear so the toast floats over the desktop) ----
        let scale = self
            .window
            .as_ref()
            .map(|w| w.scale_factor() as f32)
            .unwrap_or(1.0);
        let gpu = self.gpu.as_ref().unwrap();
        let surface = self.popup_surface.as_ref().unwrap();
        let ui = self.ui.as_mut().unwrap();
        let layers = self.popup_layers.as_ref().unwrap();
        ui::render_surface_layers(ui, gpu, surface, scale, [0.0; 4], layers);
    }
}

/// Perform an action's HTTP request off the main thread. Returns `Ok(())` on a
/// 2xx response. Shared by the popup and center action paths.
async fn send_http_action(
    url: String,
    method: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let mut req = match method.to_uppercase().as_str() {
        "POST" => client.post(&url),
        "PUT" => client.put(&url),
        "DELETE" => client.delete(&url),
        "PATCH" => client.patch(&url),
        _ => client.get(&url),
    };
    for (k, v) in &headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    let resp = req.send().await?;
    if resp.status().is_success() {
        Ok(())
    } else {
        anyhow::bail!("action returned status {}", resp.status())
    }
}

/// The configured servers with their connection state, for the tray. Map
/// entries left behind by servers removed in Settings are ignored.
fn tray_servers(
    servers: &[config::Server],
    connections: &HashMap<String, ConnectionState>,
) -> Vec<tray::TrayServer> {
    servers
        .iter()
        .map(|s| tray::TrayServer {
            label: s.label.clone(),
            url: s.url.clone(),
            status: match connections.get(&s.url) {
                Some(c) if c.connected => tray::ServerStatus::Connected,
                Some(c) if c.last_error.is_some() => tray::ServerStatus::Down,
                _ => tray::ServerStatus::Connecting,
            },
        })
        .collect()
}

/// How often the calendar is checked for its next event.
const NEXT_EVENT_POLL: std::time::Duration = std::time::Duration::from_secs(60);

/// Keep the app told about the calendar's next upcoming event: the earliest
/// event start still ahead among the reminders it has scheduled. Sends only
/// changes. Reads the slot each time, so it follows calendar reloads.
async fn poll_next_event(slot: CalendarHandleSlot, proxy: EventLoopProxy<AppEvent>) {
    let mut last: Option<UpcomingEvent> = None;
    let mut interval = tokio::time::interval(NEXT_EVENT_POLL);
    loop {
        interval.tick().await;
        let next = match slot.get() {
            Some(handle) => match handle.list_pending().await {
                Ok(pending) => {
                    let now = Utc::now();
                    pending
                        .into_iter()
                        .map(|p| p.occurrence)
                        .filter(|o| o.event_start > now)
                        .min_by_key(|o| o.event_start)
                        .map(|o| UpcomingEvent {
                            summary: o.summary,
                            start: o.event_start,
                        })
                }
                Err(e) => {
                    tracing::debug!("Calendar not ready for the tray: {e}");
                    None
                }
            },
            None => None,
        };
        if next != last {
            if proxy.send_event(AppEvent::NextEvent(next.clone())).is_err() {
                return; // The event loop is gone.
            }
            last = next;
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause == StartCause::Init && self.tray.is_none() {
            self.tray = Some(TrayState::new(
                self.config.tray_icon_style,
                &self.tray_model(),
            ));
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let window = self.create_notification_window(event_loop);
        let (gpu, popup_surface) = pollster::block_on(GpuContext::new(
            event_loop.owned_display_handle(),
            window.clone(),
        ))
        .expect("Failed to initialize GPU");

        // One shared gameui host serves all windows (all surfaces share the
        // format picked once in GpuContext::new), plus persistent command buffers
        // per window. Popup cards need separate z-layers because they overlap.
        let ui = UiHost::new(&gpu);
        let popup_layers = LayerStack::with_font_system(ui.font_system.clone());
        let center_list = ui.new_draw_list();

        self.window = Some(window);
        self.gpu = Some(gpu);
        self.popup_surface = Some(popup_surface);
        self.ui = Some(ui);
        self.popup_layers = Some(popup_layers);
        self.center_list = Some(center_list);

        if self.store.read().unwrap().ongoing_count() > 0 {
            self.show_popup_surface();
            self.needs_redraw = true;
        }

        info!("Renderer initialized, listening on port {}", self.port);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let is_popup = self.window.as_ref().map(|w| w.id()) == Some(window_id);
        let is_center = self.center.as_ref().map(|c| c.window.id()) == Some(window_id);
        let is_settings = self.settings.as_ref().map(|s| s.window.id()) == Some(window_id);

        if is_popup {
            self.handle_popup_window_event(event_loop, event);
        } else if is_center {
            self.handle_center_window_event(event_loop, event);
        } else if is_settings {
            self.handle_settings_window_event(event);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::IncomingNotification {
                server_key,
                server_label,
                payload,
            } => {
                self.handle_notification(server_key, server_label, payload);
            }
            AppEvent::ConnectionStatus {
                server_url,
                connected,
                error,
            } => {
                let connections = self.connections.clone();
                let url_for_map = server_url.clone();
                let error_for_map = error.clone();
                self._runtime.block_on(async {
                    let mut map = connections.write().await;
                    // Update in place so server-advertised calendars (set
                    // by ServerInfoReceived) survive transient status
                    // flips, but clear them on a hard disconnect — they
                    // could be stale by the time we reconnect.
                    let entry = map.entry(url_for_map).or_default();
                    entry.connected = connected;
                    entry.last_error = if connected { None } else { error_for_map };
                    if !connected {
                        entry.server_calendars.clear();
                    }
                });
                let status = if connected {
                    "connected"
                } else {
                    "disconnected"
                };
                info!("{} {}", server_url, status);
                self.tray_dirty = true;
                if let Some(settings) = &mut self.settings {
                    settings.connection_changed(&server_url);
                }
            }
            AppEvent::ServerInfoReceived { server_url, info } => {
                info!(
                    "Server {} advertised {} calendar(s)",
                    server_url,
                    info.calendars.len()
                );
                let connections = self.connections.clone();
                self._runtime.block_on(async {
                    let mut map = connections.write().await;
                    let entry = map.entry(server_url).or_default();
                    entry.server_calendars = info.calendars;
                });
                if let Some(settings) = &self.settings {
                    settings.window.request_redraw();
                }
            }
            AppEvent::NotificationResolved {
                server_key,
                resolved,
            } => {
                info!(
                    "Notification {} resolved by {} (success={})",
                    resolved.notification_id, resolved.resolved_by, resolved.success
                );
                if resolved.success {
                    let resolution = notification::Resolution {
                        by: resolved.resolved_by.clone(),
                        action: resolved.action_label.clone(),
                    };
                    if self
                        .queue
                        .mark_resolved(&server_key, &resolved.notification_id, resolution)
                    {
                        // Another client handled it: the toast says who and
                        // leaves shortly; its stored copy goes now.
                        self.store
                            .write()
                            .unwrap()
                            .remove_by_key(&server_key, &resolved.notification_id);
                        self.tray_dirty = true;
                        self.needs_redraw = true;
                    } else {
                        self.resolve_ongoing_notification(&server_key, &resolved.notification_id);
                    }
                } else {
                    if let Some(n) = self.queue.visible().iter().find(|n| {
                        n.server_key == server_key && n.server_id == resolved.notification_id
                    }) {
                        let local_id = n.id;
                        if let Some(n) = self.queue.get_mut(local_id)
                            && let Some(idx) = n
                                .payload
                                .actions
                                .iter()
                                .position(|a| a.label == resolved.action_label)
                            && let Some(state) = n.action_states.get_mut(idx)
                        {
                            *state = notification::ActionState::Error;
                        }
                        self.needs_redraw = true;
                    }
                    if self.store.write().unwrap().mark_action_error(
                        &server_key,
                        &resolved.notification_id,
                        &resolved.action_label,
                    ) && let Some(center) = &self.center
                    {
                        center.window.request_redraw();
                    }
                }
            }
            AppEvent::PopupActionResult {
                queue_id,
                action_idx,
                success,
            } => {
                if success {
                    self.store_undone_arrivals(queue_id);
                    self.dismiss_notification(queue_id);
                } else if let Some(n) = self.queue.get_mut(queue_id) {
                    if let Some(s) = n.action_states.get_mut(action_idx) {
                        *s = notification::ActionState::Error;
                    }
                    self.needs_redraw = true;
                }
            }
            AppEvent::NotificationExpired {
                server_key,
                expired,
            } => {
                info!("Notification {} expired", expired.notification_id);
                // A copy already in the center (its popup timed out first)
                // keeps its place but loses its now-dead actions.
                let mut store_changed = self
                    .store
                    .write()
                    .unwrap()
                    .mark_timed_out(&server_key, &expired.notification_id);
                // TODO: keep the popup visible with a disabled "Timed out"
                // pill instead of dismissing it. See TODO.md.
                if let Some(notification) = self
                    .queue
                    .remove_by_key(&server_key, &expired.notification_id)
                {
                    // Missed while on screen: keep it in the center, like a
                    // popup that expires on its own.
                    if !store_changed
                        && notification.payload.store_on_expire
                        && notification.payload.lifecycle.is_none()
                    {
                        self.store.write().unwrap().add_timed_out(
                            notification.payload,
                            notification.server_key,
                            notification.server_label,
                        );
                        store_changed = true;
                    }
                    if !self.queue.is_empty() {
                        self.dismiss_anim_start = Some(Instant::now());
                    }
                    self.needs_redraw = true;
                }
                if store_changed {
                    self.tray_dirty = true;
                    if let Some(center) = &self.center {
                        center.window.request_redraw();
                    }
                }
            }
            AppEvent::ToggleCenter => {
                self.toggle_center(event_loop);
            }
            AppEvent::CenterDirty => {
                // Store changed via HTTP — center and popup indicator pick it up.
                self.tray_dirty = true;
                if let Some(center) = &self.center {
                    center.window.request_redraw();
                }
                if self.store.read().unwrap().ongoing_count() > 0 {
                    self.show_popup_surface();
                }
                self.needs_redraw = true;
            }
            AppEvent::OpenSettings => {
                self.open_settings(event_loop);
            }
            AppEvent::ConfigChanged => {
                // Don't reload while settings window is open (user is editing)
                if self.settings.is_some() {
                    return;
                }
                let config_path = Config::path();
                match Config::load(&config_path) {
                    Ok(new_config) => {
                        info!("Config file changed, reloading");
                        self.apply_config(new_config);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to reload config: {}", e);
                    }
                }
            }
            AppEvent::TestServer { url, secret } => {
                let proxy = self.event_proxy.clone();
                let client_name = self.config.name.clone();
                self._runtime.spawn(async move {
                    let outcome = client::test_connection(&url, &secret, &client_name).await;
                    let _ = proxy.send_event(AppEvent::ServerTestResult {
                        url,
                        secret,
                        outcome,
                    });
                });
            }
            AppEvent::ServerTestResult {
                url,
                secret,
                outcome,
            } => {
                if let Some(settings) = &mut self.settings {
                    settings.test_finished(&url, &secret, outcome);
                }
            }
            AppEvent::SetDnd(choice) => {
                self.set_dnd(choice);
            }
            AppEvent::ClearAll => {
                self.clear_all();
            }
            AppEvent::ReconnectServer(url) => {
                self.reconnect_servers(|u| u == url);
            }
            AppEvent::ReconnectAll => {
                self.reconnect_servers(|_| true);
            }
            AppEvent::ToggleAutostart => {
                let result = if autostart::is_autostart_installed() {
                    autostart::uninstall_autostart()
                } else {
                    autostart::install_autostart()
                };
                if let Err(e) = result {
                    tracing::error!("Failed to change autostart: {e}");
                }
                self.tray_dirty = true;
            }
            AppEvent::NextEvent(event) => {
                self.next_event = event;
                self.tray_dirty = true;
            }
            AppEvent::Quit => {
                event_loop.exit();
            }
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        if let Some(center) = &self.center {
            center.window.request_redraw();
        }
        if let Some(settings) = &self.settings {
            settings.window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A timed Do Not Disturb may have run out since the last turn.
        self.sync_dnd();
        // Whatever the tray counts changed, so may the icons in use.
        self.icons_dirty |= self.tray_dirty;
        self.refresh_tray();
        self.sweep_icons();

        // Center needs continuous redraw during its slide animation.
        // (Popup hover-expand and dismiss animations self-sustain: each
        // render_popup frame re-sets needs_redraw while a transition is in
        // flight, and cursor events kick the first frame.)
        if let Some(center) = &self.center
            && center.is_animating()
        {
            self.needs_redraw = true;
        }

        if self.needs_redraw {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            if let Some(center) = &self.center {
                center.window.request_redraw();
            }
            self.needs_redraw = false;
        }

        // Decide how long to sleep. Default: block until the next OS event —
        // no busy polling. Time-based work (popup auto-expiry, the settings
        // window's caret and pending save) folds in a `WaitUntil` deadline
        // so we wake exactly when needed instead of redrawing every frame.
        let now = Instant::now();
        let mut deadline: Option<Instant> = None;

        let due = self.settings.as_mut().and_then(|s| s.take_due_save(now));
        if let Some(config) = due {
            self.save_and_apply_config(config);
        }
        if let Some(at) = self.settings.as_mut().and_then(|s| s.tick(now)) {
            deadline = Some(deadline.map_or(at, |e| e.min(at)));
        }

        // Popup auto-expiry: wake when the soonest card times out so
        // render_popup can prune it. Already-due => redraw immediately.
        if let Some(remaining) = self.queue.next_expiry_in() {
            if remaining.is_zero() {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            } else {
                let at = now + remaining;
                deadline = Some(deadline.map_or(at, |e| e.min(at)));
            }
        }

        // Do Not Disturb running out: wake to bring popups back and update
        // the tray.
        if let Some(ends) = self.dnd.ends_at(Utc::now()) {
            let remaining = (ends - Utc::now()).to_std().unwrap_or_default();
            let at = now + remaining;
            deadline = Some(deadline.map_or(at, |e| e.min(at)));
        }

        event_loop.set_control_flow(match deadline {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }
}

/// Whether a client should be started for `server`: one whose address
/// isn't a WebSocket URL would only fail, over and over.
fn connectable(server: &config::Server) -> bool {
    settings::url_error(&server.url).is_none()
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    // Parse CLI flags
    let mut port = DEFAULT_PORT;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-install-autostart" | "--install-autostart" => {
                autostart::install_autostart()?;
                println!("Autostart installed.");
                return Ok(());
            }
            "-uninstall-autostart" | "--uninstall-autostart" => {
                autostart::uninstall_autostart()?;
                println!("Autostart uninstalled.");
                return Ok(());
            }
            "-port" | "--port" => {
                i += 1;
                port = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("-port requires a value"))?
                    .parse::<u16>()
                    .map_err(|_| anyhow::anyhow!("-port value must be a valid port number"))?;
            }
            "-help" | "--help" | "-h" => {
                println!(
                    "Usage: cross-notifier [-port N] [-install-autostart] [-uninstall-autostart]"
                );
                return Ok(());
            }
            arg => {
                eprintln!("Unknown flag: {}", arg);
                eprintln!(
                    "Usage: cross-notifier [-port N] [-install-autostart] [-uninstall-autostart]"
                );
                std::process::exit(1);
            }
        }
        i += 1;
    }

    info!("cross-notifier daemon starting on port {}", port);

    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;

    // Set up tray menu event handlers (must be before event loop starts)
    let proxy = event_loop.create_proxy();
    tray::setup_event_handlers(&proxy);

    let mut app = App::new(&event_loop, port);

    event_loop.run_app(&mut app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_servers_lists_configured_servers_with_their_state() {
        use tray::ServerStatus::*;
        let server = |url: &str| config::Server {
            label: String::new(),
            url: url.to_string(),
            secret: String::new(),
        };
        let state = |connected, error: Option<&str>| ConnectionState {
            connected,
            last_error: error.map(str::to_string),
            ..Default::default()
        };
        let servers = [
            server("ws://a/ws"),
            server("ws://b/ws"),
            server("ws://c/ws"),
            server("ws://d/ws"),
        ];
        let mut map = HashMap::new();
        map.insert("ws://a/ws".to_string(), state(true, None));
        map.insert("ws://b/ws".to_string(), state(false, Some("refused")));
        // c disconnected cleanly and is retrying; d has never reported; a
        // removed server is still in the map.
        map.insert("ws://c/ws".to_string(), state(false, None));
        map.insert("ws://removed/ws".to_string(), state(true, None));
        let statuses: Vec<_> = tray_servers(&servers, &map)
            .into_iter()
            .map(|s| (s.url, s.status))
            .collect();
        assert_eq!(
            statuses,
            [
                ("ws://a/ws".to_string(), Connected),
                ("ws://b/ws".to_string(), Down),
                ("ws://c/ws".to_string(), Connecting),
                ("ws://d/ws".to_string(), Connecting),
            ]
        );
        assert!(tray_servers(&[], &map).is_empty());
    }

    #[test]
    fn popup_sits_in_the_top_right_of_the_monitor() {
        let (x, y) = popup_origin((0, 0), (3440, 1440), 1.0);
        let right_gap = 3440 - (x + NOTIFICATION_W as i32);
        assert_eq!(right_gap, (26.0 - card::MARGIN as f64) as i32);
        assert_eq!(y, (40.0 - card::MARGIN as f64) as i32);
    }

    #[test]
    fn popup_origin_scales_with_the_monitor() {
        let (x, y) = popup_origin((0, 0), (3456, 2234), 2.0);
        let right_gap = 3456 - (x + NOTIFICATION_W as i32 * 2);
        assert_eq!(right_gap, ((26.0 - card::MARGIN as f64) * 2.0) as i32);
        assert_eq!(y, ((40.0 - card::MARGIN as f64) * 2.0) as i32);
    }

    #[test]
    fn popup_origin_follows_a_monitor_that_is_not_at_the_origin() {
        let base = popup_origin((0, 0), (1920, 1080), 1.0);
        let moved = popup_origin((-1920, 300), (1920, 1080), 1.0);
        assert_eq!(moved, (base.0 - 1920, base.1 + 300));
    }
}
