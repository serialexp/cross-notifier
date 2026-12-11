//! The settings window: gameui's settings view over the daemon's config, in
//! an OS window with a title bar of its own. Changes save as they are made,
//! a moment after the last one; servers save when their editor's Done is
//! pressed.

mod model;
mod pages;
mod schema;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes};

use wgpu_gameui::layout::Rect;
use wgpu_gameui::{
    CaptionKeys, ClickTracker, DragTracker, FrameState, HostEvent, InputState, LayerStack,
    ManualNav, SettingsFrame, SettingsState, SettingsView, StyleResolver, TITLE_BAR_HEIGHT, Theme,
    TitleBar, TitleStrip, UiContext, UiState, WindowControl,
};

use crate::app::AppEvent;
use crate::autostart;
use crate::config::Config;
use crate::gpu::{GpuContext, WindowSurface};
use crate::server::ConnectionMap;
use crate::sound;
use crate::ui::UiHost;

pub use model::url_error;
use model::{Model, saved_to};
use pages::{Pages, Request};
use schema::{CAL_FILE, SCHEMA, STARTUP_AUTO};

const TITLE: &str = "Cross-Notifier Settings";
/// The design's window, and the smallest it resizes to.
const SIZE: LogicalSize<f64> = LogicalSize::new(860.0, 620.0);
const MIN_SIZE: LogicalSize<f64> = LogicalSize::new(560.0, 380.0);
/// How long after the last change the config is saved: long enough that
/// typing a name doesn't restart the server clients on every key.
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// The page list's width, as the design draws it.
const NAV_W: f32 = 150.0;

/// The settings view and everything it keeps between frames: what the
/// window draws, apart from the window itself. Tests draw it headless.
struct View {
    pages: Pages,
    state: SettingsState,
    ui_state: UiState,
    /// Kept across frames so the text caches stay warm.
    layers: LayerStack,
    input: InputState,
    theme: Theme,
}

/// What a frame asked of the window.
struct FrameOut {
    control: Option<WindowControl>,
    /// The calendar file's Browse key was pressed.
    browse_calendar: bool,
    close: bool,
    /// Start at login was turned on or off.
    autostart: Option<bool>,
    /// Seconds until the view changes by itself.
    repaint_in: Option<f32>,
}

impl View {
    fn new(model: Model, footer: String, theme: Theme, layers: LayerStack) -> Self {
        Self {
            pages: Pages::new(model, footer),
            state: SettingsState::new(),
            ui_state: UiState::new(),
            layers,
            input: InputState::default(),
            theme,
        }
    }

    /// Lay out and draw one frame of `size`, under `strip`, into `layers`.
    fn frame(&mut self, strip: &TitleStrip, [width, height]: [f32; 2], dt: f32) -> FrameOut {
        let Self {
            pages,
            state,
            ui_state,
            layers,
            input,
            theme,
        } = self;
        layers.clear();
        ui_state.set_screen(width, height);
        wgpu_gameui::map_keyboard(input);
        ui_state.begin_frame(input, theme, dt, &ManualNav);
        let popup = ui_state.push_dropdown_layer(layers);
        let base_input = layers.input_for_base(input);
        let styles = StyleResolver::new(theme);

        let bar = Rect::new(0.0, 0.0, width, TITLE_BAR_HEIGHT);
        let control = {
            let mut ui = UiContext::interactive_layers(layers, &base_input, ui_state, theme);
            ui.with_draw_context(|cx| strip.draw(bar, cx)).flatten()
        };

        pages.sync();
        let mut values = std::mem::take(&mut pages.model.values);
        let (mut changed, browse, close, custom_pick) = {
            let mut view = SettingsView::new(SCHEMA).hooks(pages).nav_width(NAV_W);
            let rect = Rect::new(0.0, TITLE_BAR_HEIGHT, width, height - TITLE_BAR_HEIGHT);
            let frame = SettingsFrame::new(layers.base_mut(), &base_input, ui_state, theme);
            let out = view.draw(rect, &mut values, state, frame);
            let mut changed = out.changed;
            let mut custom_pick = None;
            if let Some((id, index)) = ui_state.draw_dropdown_layer(layers, popup, &styles, input) {
                match view.picked(id, index, &mut values, state) {
                    Some(key) => changed.push(key),
                    None => custom_pick = Some((id, index)),
                }
            }
            (changed, out.browse, out.close, custom_pick)
        };
        pages.model.values = values;
        if let Some((id, index)) = custom_pick {
            pages.picked(id, index);
        }
        changed.dedup();
        let mut autostart = None;
        for key in changed {
            pages.model.value_changed(key);
            if key == STARTUP_AUTO {
                autostart = Some(pages.model.values.flag(STARTUP_AUTO));
            }
        }

        state.draw_tooltip_layer(layers, &styles);
        let result = ui_state.end_frame(layers.layers());
        let repaint_in = [result.next_deadline, layers.next_repaint()]
            .into_iter()
            .flatten()
            .reduce(f32::min);
        FrameOut {
            control,
            browse_calendar: browse == Some(CAL_FILE),
            close,
            autostart,
            repaint_in,
        }
    }
}

pub struct SettingsWindow {
    pub window: Arc<Window>,
    pub surface: WindowSurface,
    view: View,
    drag: DragTracker,
    clicks: ClickTracker,
    title_bar: TitleBar,
    focused: bool,
    start: Instant,
    last_frame: Instant,
    connections: ConnectionMap,
    event_proxy: EventLoopProxy<AppEvent>,
    /// The model's revision when the last frame ended.
    seen: u64,
    /// When the changes made so far are saved.
    save_at: Option<Instant>,
    /// When the view next changes by itself (a caret, a tooltip's delay).
    repaint_at: Option<Instant>,
    /// The window asked to be closed (its close key, or Escape).
    close: bool,
}

impl SettingsWindow {
    pub fn new(
        event_loop: &ActiveEventLoop,
        gpu: &GpuContext,
        host: &UiHost,
        config: &Config,
        connections: ConnectionMap,
        event_proxy: EventLoopProxy<AppEvent>,
    ) -> Self {
        let attributes = TitleBar::apply(
            WindowAttributes::default()
                .with_title(TITLE)
                .with_inner_size(SIZE)
                .with_min_inner_size(MIN_SIZE)
                .with_resizable(true),
        );
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .expect("Failed to create settings window"),
        );
        let surface = gpu
            .create_surface(window.clone())
            .expect("Failed to create settings surface");

        let snapshot = connections
            .try_read()
            .map(|map| map.clone())
            .unwrap_or_default();
        let model = Model::new(
            config.clone(),
            autostart::is_autostart_installed(),
            snapshot,
        );
        let footer = saved_to(&Config::path(), dirs::home_dir().as_deref());
        let seen = model.revision();
        let mut view = View::new(
            model,
            footer,
            (*host.theme).clone(),
            LayerStack::with_font_system(host.font_system.clone()),
        );

        let clipboard = std::rc::Rc::new(std::cell::RefCell::new(arboard::Clipboard::new().ok()));
        view.ui_state.set_clipboard(
            {
                let clipboard = clipboard.clone();
                move || {
                    (clipboard.borrow_mut().as_mut())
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
            view,
            drag: DragTracker::new(),
            clicks: ClickTracker::new(),
            title_bar: TitleBar::default(),
            focused: true,
            start: Instant::now(),
            last_frame: Instant::now(),
            connections,
            event_proxy,
            seen,
            save_at: None,
            repaint_at: None,
            close: false,
        }
    }

    /// The title strip as this frame draws it.
    fn strip(&self) -> TitleStrip<'static> {
        strip(
            self.title_bar.inset(),
            self.title_bar.maximised(),
            self.focused,
        )
    }

    fn logical_size(&self) -> [f32; 2] {
        let scale = self.window.scale_factor() as f32;
        let (width, height) = self.surface.size;
        [width as f32 / scale, height as f32 / scale]
    }

    /// Feed a window event to the view. Returns whether it should be
    /// redrawn. The caller handles `CloseRequested`, `Resized` and
    /// `RedrawRequested`.
    pub fn on_window_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::Focused(focused) => {
                self.focused = *focused;
                return true;
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if self.press_frame() => return true,
            _ => {}
        }
        let Some(host_event) = HostEvent::from_winit(event, self.window.scale_factor()) else {
            return false;
        };
        self.view.input.apply(&host_event);
        true
    }

    /// A press on the window's frame: its title strip moves it, and its
    /// edges resize it where the app draws them. Returns whether the
    /// platform took the press.
    fn press_frame(&mut self) -> bool {
        let at = [self.view.input.mouse_x, self.view.input.mouse_y];
        let size = self.logical_size();
        let bar = Rect::new(0.0, 0.0, size[0], TITLE_BAR_HEIGHT);
        let strip = self.strip();
        if let Some(edge) = self.title_bar.resize_edge(at, size, strip.keys_area(bar)) {
            return self.window.drag_resize_window(edge.into()).is_ok();
        }
        strip.drags_window_at(bar, at[0], at[1])
            && self.title_bar.press(&self.window, at, Instant::now())
    }

    /// Draw one frame, then do what it asked for.
    pub fn render(&mut self, host: &mut UiHost, gpu: &GpuContext) {
        if let Ok(map) = self.connections.try_read() {
            self.view.pages.model.connections.clone_from(&map);
        }
        let scale = self.window.scale_factor();
        self.title_bar.sync(&self.window, TITLE_BAR_HEIGHT, scale);

        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32();
        self.last_frame = now;
        self.drag.update(&mut self.view.input);
        self.clicks
            .update(&mut self.view.input, self.start.elapsed().as_secs_f64());

        let strip = self.strip();
        let out = self.view.frame(&strip, self.logical_size(), dt);
        crate::ui::render_surface_layers(
            host,
            gpu,
            &self.surface,
            scale as f32,
            self.view.theme.background,
            &self.view.layers,
        );
        self.view.input.end_frame();
        self.repaint_at = out
            .repaint_in
            .map(|seconds| now + Duration::from_secs_f32(seconds.max(0.0)));

        match out.control {
            Some(WindowControl::Close) => self.close = true,
            Some(WindowControl::Minimise) => self.window.set_minimized(true),
            Some(WindowControl::ToggleMaximise) => {
                self.window.set_maximized(!self.window.is_maximized());
            }
            None => {}
        }
        self.close |= out.close;
        if let Some(on) = out.autostart {
            set_autostart(on);
        }
        if out.browse_calendar {
            self.pick_calendar_file();
        }
        self.run_requests();

        let revision = self.view.pages.model.revision();
        if revision != self.seen {
            self.seen = revision;
            self.save_at = Some(Instant::now() + SAVE_DELAY);
        }
    }

    /// Ask for the calendar file, then show it.
    fn pick_calendar_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("iCalendar", &["ics"])
            .pick_file()
        else {
            return;
        };
        let model = &mut self.view.pages.model;
        if model
            .values
            .set(CAL_FILE, path.to_string_lossy().into_owned().into())
        {
            model.value_changed(CAL_FILE);
        }
        self.window.request_redraw();
    }

    /// Do what the rows asked for this frame.
    fn run_requests(&mut self) {
        for request in std::mem::take(&mut self.view.pages.requests) {
            match request {
                Request::Test { url, secret } => {
                    let _ = self
                        .event_proxy
                        .send_event(AppEvent::TestServer { url, secret });
                }
                Request::PickSound(key) => {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Audio", &["wav", "mp3", "ogg", "flac"])
                        .pick_file()
                    {
                        let path = path.to_string_lossy().into_owned();
                        self.view
                            .pages
                            .model
                            .edit_rule(key, |rule| rule.sound = path);
                        self.window.request_redraw();
                    }
                }
                Request::Play(name) => sound::play_sound(&name),
            }
        }
    }

    /// Whether the window asked to be closed.
    pub fn wants_close(&self) -> bool {
        self.close
    }

    /// Redraw when the view is due to change by itself. Returns when the
    /// window next needs the event loop: its next repaint or its save.
    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.repaint_at.is_some_and(|at| at <= now) {
            self.repaint_at = None;
            self.window.request_redraw();
        }
        [self.repaint_at, self.save_at].into_iter().flatten().min()
    }

    /// The config to save, once its changes have settled.
    pub fn take_due_save(&mut self, now: Instant) -> Option<Config> {
        if self.save_at.is_none_or(|at| at > now) {
            return None;
        }
        self.take_save()
    }

    /// The config to save now, settled or not: the window is closing.
    pub fn take_save(&mut self) -> Option<Config> {
        self.save_at = None;
        self.view.pages.model.take_save()
    }

    /// The client of `url` reported in.
    pub fn connection_changed(&mut self, url: &str) {
        self.view.pages.model.connection_changed(url);
        self.window.request_redraw();
    }

    /// A Test finished. Ignored unless this window started it.
    pub fn test_finished(&mut self, url: &str, secret: &str, outcome: Result<(), String>) {
        if self.view.pages.model.test_finished(url, secret, outcome) {
            self.window.request_redraw();
        }
    }
}

/// The title strip: the window's name and its caption keys.
fn strip(inset: f32, maximised: bool, focused: bool) -> TitleStrip<'static> {
    TitleStrip::new(TITLE)
        .inset(inset)
        .keys(CaptionKeys::All)
        .state(FrameState { maximised, focused })
}

fn set_autostart(on: bool) {
    let result = if on {
        autostart::install_autostart()
    } else {
        autostart::uninstall_autostart()
    };
    if let Err(error) = result {
        tracing::error!("Failed to change autostart: {error}");
    }
}
