// Notification center panel (wgpu-gameui DrawList), in the Forge style.
// A persistent side panel displaying stored notifications with scroll, dismiss, and actions.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use wgpu_gameui::layout::{CrossAlign, HStack, LayoutNode, Rect as GRect};
use wgpu_gameui::{
    Button, CornerRadii, DrawContext, DrawList, FocusState, IconKey, Ink, InputState, PhosphorIcon,
    StyleResolver, SurfacePainter, TextSize, Theme, Tone,
};

use crate::card::{self, CardAction, CardPaint, CardView};
use crate::gpu::WindowSurface;
use crate::notification::ActionState;
use crate::store::{SharedStore, StoredNotification};
use crate::ui::UiHost;

// Layout constants (matching Go daemon)
pub const CENTER_W: f32 = 340.0;
/// Transparent margin left of, above and below the panel, so its drop shadow
/// has room inside the window (the right edge sits against the screen edge).
/// Same as the popup's.
pub const CENTER_MARGIN: f32 = card::MARGIN;
/// Center window width: the panel plus its left margin.
pub const CENTER_WINDOW_W: f32 = CENTER_W + CENTER_MARGIN;
const HEADER_H: f32 = 40.0;
const CARD_GAP: f32 = 8.0;
const CARD_PADDING: f32 = 10.0;
const CARD_W: f32 = CENTER_W - CARD_PADDING * 2.0;
const SCROLL_SPEED: f32 = 28.0;
const SCROLL_BAR_W: f32 = 6.0;
const SCROLL_BAR_MIN_H: f32 = 24.0;
const SLIDE_DURATION_MS: f32 = 200.0;
const HEADER_BUTTON_GAP: f32 = 8.0;
/// The panel is the theme's backdrop at this opacity, so the cards (panel
/// surfaces) read as raised above it.
const PANEL_ALPHA: f32 = 0.95;

/// Caption of the disabled pill that replaces a timed-out card's actions.
const TIMED_OUT_LABEL: &str = "Timed out";

fn close_key() -> IconKey {
    IconKey::new(PhosphorIcon::X, IconKey::TOOLBAR).tone(Tone::Ghost)
}

fn header_button_rects(list: &mut DrawList, theme: &Theme, x_offset: f32) -> (GRect, GRect) {
    let s = StyleResolver::new(theme);
    let clear_size = Button::new("Clear All").intrinsic_size(list, &s);
    let [close_w, close_h] = close_key().outer_size(&s);
    let layout = HStack::new(HEADER_BUTTON_GAP)
        .child_fill(clear_size.1)
        .child(clear_size.0, clear_size.1)
        .align(CrossAlign::Center)
        .child(close_w, close_h)
        .align(CrossAlign::Center)
        .layout(GRect::new(x_offset, 0.0, CENTER_W - 8.0, HEADER_H));
    (layout.get(2), layout.get(3))
}

/// Stable atlas key for a stored notification's icon.
fn icon_key(id: i64) -> String {
    format!("center-{id}")
}

/// Smoothstep easing for the hover-expand animation.
fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// CPU-only state needed to lay out and build a notification-center frame.
///
/// Deliberately contains no winit window or wgpu surface, so tests and headless
/// renderers exercise the same frame builder as the live notification center.
struct CenterFrameState {
    panel_h: f32,
    scroll_offset: f32,
    content_height: f32,
    slide_t: f32,
    cursor_pos: (f64, f64),
    hovered_card_id: Option<i64>,
    hovered_clear_all: bool,
    hovered_close: bool,
    hovered_action: Option<(i64, usize)>,
    expand_states: std::collections::HashMap<i64, f32>,
    icon_ids: HashSet<i64>,
}

impl CenterFrameState {
    fn new(panel_h: f32) -> Self {
        Self {
            panel_h,
            scroll_offset: 0.0,
            content_height: 0.0,
            slide_t: 0.0,
            cursor_pos: (-1.0, -1.0),
            hovered_card_id: None,
            hovered_clear_all: false,
            hovered_close: false,
            hovered_action: None,
            expand_states: std::collections::HashMap::new(),
            icon_ids: HashSet::new(),
        }
    }

    /// How far the panel is pushed right by the slide animation, in panel
    /// space. Fully closed moves the shadow off-screen along with the panel.
    fn slide_offset(&self) -> f32 {
        (1.0 - self.slide_t) * CENTER_WINDOW_W
    }

    /// Build the exact frame consumed by the live renderer without requiring a
    /// window or surface, making it usable by CPU layout checks and screenshots.
    ///
    /// Everything is drawn in panel space: the panel's top-left is the origin,
    /// offset into the window by [`CENTER_MARGIN`].
    fn build_frame(
        &mut self,
        list: &mut DrawList,
        theme: &Theme,
        notifications: &[StoredNotification],
    ) {
        let s = StyleResolver::new(theme);
        let slide_offset = self.slide_offset();
        let content_y = HEADER_H;
        let content_h = self.panel_h - HEADER_H;

        list.push_transform();
        list.translate(CENTER_MARGIN, CENTER_MARGIN);

        // The panel owns scroll content whose logical bounds exceed the visible
        // viewport, so name the aggregate without declaring the viewport as a
        // hard allocation boundary.
        list.push_debug_scope("center.panel");
        // The popup's drop shadow, so the panel lifts off the desktop the same way.
        list.box_shadow_outset(
            GRect::new(slide_offset, 0.0, CENTER_W, self.panel_h),
            CornerRadii::default(),
            card::popup_shadow(theme),
        );
        let bg = theme.background;
        list.quad(
            slide_offset,
            0.0,
            CENTER_W,
            self.panel_h,
            [bg[0], bg[1], bg[2], PANEL_ALPHA],
        );
        // Hard left edge against the desktop.
        list.quad(slide_offset, 0.0, 1.0, self.panel_h, theme.panel_border);
        list.push_debug_scope_rect(
            "center.header",
            GRect::new(slide_offset, 0.0, CENTER_W, HEADER_H),
        );
        self.draw_header(list, theme, slide_offset, notifications.is_empty());
        list.pop_debug_scope();

        if notifications.is_empty() {
            let text = "No notifications";
            let tw = s.sans_width(list, text, TextSize::Row);
            let tx = slide_offset + (CENTER_W - tw) * 0.5;
            let ty = content_y + content_h * 0.4;
            list.text(s.sans_block(text, tx, ty, TextSize::Row, Ink::Dim));
        } else {
            self.content_height = self.calculate_content_height(notifications, list, theme);
            let max_scroll = (self.content_height - content_h).max(0.0);
            self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

            list.push_clip_viewport(GRect::new(slide_offset, content_y, CENTER_W, content_h));
            // Cards start a gap below the header divider.
            let mut y = content_y + CARD_GAP - self.scroll_offset;
            for notification in notifications {
                let view = self.view(notification);
                let expand_t = self.expand_t(notification.id);
                let card_h = card::card_height(list, theme, &view, CARD_W, expand_t);
                let rect = GRect::new(slide_offset + CARD_PADDING, y, CARD_W, card_h);
                list.push_debug_scope_rect(format!("center.card.{}", notification.id), rect);
                card::draw_card(
                    list,
                    theme,
                    &view,
                    CardPaint {
                        rect,
                        expand_t,
                        hovered: self.hovered_card_id == Some(notification.id),
                        controls: Some((self.cursor_pos.0 as f32, self.cursor_pos.1 as f32)),
                        shadow: false,
                    },
                );
                list.pop_debug_scope();
                y += card_h + CARD_GAP;
            }
            list.pop_clip();

            if self.content_height > content_h {
                list.push_debug_scope("center.scrollbar");
                self.draw_scroll_bar(list, theme, slide_offset, content_y, content_h);
                list.pop_debug_scope();
            }
        }
        list.pop_debug_scope();
        list.pop_transform();
    }

    /// The card for a stored notification.
    fn view<'a>(&self, notif: &'a StoredNotification) -> CardView<'a> {
        let via_server = card::via_server(&notif.server_key, &notif.server_label);
        CardView {
            title: &notif.payload.title,
            message: &notif.payload.message,
            meta: card::meta_text(
                &notif.payload.source,
                via_server,
                &notif.server_label,
                Some(&format_time_ago(notif.created_at)),
            ),
            via_server,
            severity: card::severity(&notif.payload.status),
            icon_key: self
                .icon_ids
                .contains(&notif.id)
                .then(|| icon_key(notif.id)),
            actions: if notif.timed_out && !notif.payload.actions.is_empty() {
                // The response window closed: the actions can no longer be
                // taken, so one disabled pill says why they are gone.
                vec![CardAction {
                    label: TIMED_OUT_LABEL,
                    state: Some(ActionState::Disabled),
                }]
            } else {
                // The center only tracks per-action failure; everything else is idle.
                notif
                    .payload
                    .actions
                    .iter()
                    .enumerate()
                    .map(|(i, action)| CardAction {
                        label: &action.label,
                        state: notif
                            .errored_actions
                            .contains(&i)
                            .then_some(ActionState::Error),
                    })
                    .collect()
            },
            closable: false,
        }
    }

    /// Eased hover-expand progress of a card.
    fn expand_t(&self, id: i64) -> f32 {
        ease(self.expand_states.get(&id).copied().unwrap_or(0.0))
    }
}

pub struct CenterState {
    pub window: Arc<winit::window::Window>,
    pub surface: WindowSurface,

    frame: CenterFrameState,

    // Slide animation
    pub closing: bool,
    slide_start: Option<Instant>,

    // Guard: ignore focus-loss shortly after opening (tray menu steals focus on macOS)
    created_at: Instant,
    last_frame_time: Instant,
}

impl CenterState {
    pub fn new(window: Arc<winit::window::Window>, surface: WindowSurface) -> Self {
        let panel_h = panel_height(surface.size.1, window.scale_factor());
        let now = Instant::now();
        Self {
            window,
            surface,
            frame: CenterFrameState::new(panel_h),
            closing: false,
            slide_start: Some(now),
            created_at: now,
            last_frame_time: now,
        }
    }

    pub fn frame_dt(&mut self) -> f32 {
        let now = Instant::now();
        let dt = (now - self.last_frame_time).as_secs_f32().min(0.1);
        self.last_frame_time = now;
        dt
    }

    pub fn start_closing(&mut self) {
        if !self.closing {
            self.closing = true;
            self.slide_start = Some(Instant::now());
        }
    }

    pub fn is_fully_closed(&self) -> bool {
        self.closing && self.frame.slide_t <= 0.0
    }

    pub fn is_animating(&self) -> bool {
        self.slide_start.is_some() || self.frame.is_expand_animating()
    }

    /// Whether focus-loss should trigger a close.
    /// Returns false during the first 500ms to avoid tray-menu focus steal on macOS.
    pub fn should_close_on_focus_loss(&self) -> bool {
        self.created_at.elapsed() > std::time::Duration::from_millis(500)
    }

    /// `x`/`y` are logical window coordinates; the frame works in panel space.
    pub fn on_cursor_moved(&mut self, x: f64, y: f64) {
        let margin = f64::from(CENTER_MARGIN);
        self.frame.cursor_pos = (x - margin, y - margin);
    }

    pub fn on_cursor_left(&mut self) {
        self.frame.cursor_pos = (-1.0, -1.0);
    }

    pub fn on_scroll(&mut self, delta_y: f32) {
        self.frame.scroll_offset -= delta_y * SCROLL_SPEED;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let visible_h = self.frame.panel_h - HEADER_H;
        let max = (self.frame.content_height - visible_h).max(0.0);
        self.frame.scroll_offset = self.frame.scroll_offset.clamp(0.0, max);
    }

    /// Returns the clicked element, if any.
    pub fn on_click(&self, _store: &SharedStore) -> Option<CenterClick> {
        let (cx, cy) = self.frame.cursor_pos;
        let cx = cx as f32 - self.frame.slide_offset();

        // Close button (top-right)
        if self.frame.hovered_close {
            return Some(CenterClick::Close);
        }

        // Clear All button
        if self.frame.hovered_clear_all {
            return Some(CenterClick::ClearAll);
        }

        // Action button
        if let Some((id, idx)) = self.frame.hovered_action {
            return Some(CenterClick::Action(id, idx));
        }

        // Click on a card body (expand/collapse or no-op)
        if (0.0..=CENTER_W).contains(&cx)
            && cy as f32 > HEADER_H
            && let Some(id) = self.frame.hovered_card_id
        {
            return Some(CenterClick::CardBody(id));
        }

        None
    }

    /// Register icons (in the shared atlas) for notifications that don't have one
    /// yet. Keyed `center-{id}`; drawn later via `DrawList::icon`.
    pub fn ensure_icons(&mut self, store: &SharedStore, host: &mut UiHost) {
        let store = store.read().unwrap();
        for notif in store.list() {
            if self.frame.icon_ids.contains(&notif.id) {
                continue;
            }
            if !notif.payload.icon_data.is_empty()
                && let Ok(img) = crate::icon::load_from_base64_pub(&notif.payload.icon_data)
            {
                host.register_image(&icon_key(notif.id), &img);
                self.frame.icon_ids.insert(notif.id);
            }
        }
    }

    /// Drop atlas images + expand state for notifications no longer in the store.
    pub fn prune_icons(&mut self, store: &SharedStore, host: &mut UiHost) {
        let store = store.read().unwrap();
        let ids: HashSet<i64> = store.list().iter().map(|n| n.id).collect();
        let stale: Vec<i64> = self
            .frame
            .icon_ids
            .iter()
            .filter(|id| !ids.contains(id))
            .copied()
            .collect();
        for id in stale {
            host.unregister_image(&icon_key(id));
            self.frame.icon_ids.remove(&id);
        }
        self.frame.expand_states.retain(|id, _| ids.contains(id));
    }

    /// Advance animations and build this frame's draw list. The caller presents
    /// `self.surface` via `ui::render_surface` afterwards.
    pub fn build(&mut self, list: &mut DrawList, theme: &Theme, store: &SharedStore, dt: f32) {
        // Update slide animation
        if let Some(start) = self.slide_start {
            let elapsed = start.elapsed().as_secs_f32() * 1000.0;
            let t = (elapsed / SLIDE_DURATION_MS).clamp(0.0, 1.0);

            if self.closing {
                // Ease-in cubic: t^3
                let eased = t * t * t;
                self.frame.slide_t = 1.0 - eased;
            } else {
                // Ease-out cubic: 1 - (1-t)^3
                let inv = 1.0 - t;
                let eased = 1.0 - inv * inv * inv;
                self.frame.slide_t = eased;
            }

            if t >= 1.0 {
                self.slide_start = None;
            }
        }

        let slide_offset = self.frame.slide_offset();
        self.frame.panel_h = panel_height(self.surface.size.1, self.window.scale_factor());

        let store_guard = store.read().unwrap();
        let notifications = store_guard.list();
        let (cx, cy) = self.frame.cursor_pos;
        self.frame.update_hover(
            notifications,
            list,
            theme,
            cx as f32 - slide_offset,
            cy as f32,
        );
        self.frame.update_expand(notifications, list, theme, dt);
        self.frame.build_frame(list, theme, notifications);
    }
}

impl CenterFrameState {
    fn draw_header(&self, list: &mut DrawList, theme: &Theme, x_offset: f32, is_empty: bool) {
        let s = StyleResolver::new(theme);
        let title = "Notifications";
        let block = s.sans_block(title, 0.0, 0.0, TextSize::Menu, Ink::Title);
        let title_h = list.measure_block(&block).1;
        list.text(s.sans_block(
            title,
            x_offset + CARD_PADDING,
            (HEADER_H - title_h) * 0.5,
            TextSize::Menu,
            Ink::Title,
        ));
        // Divider between the header and the scrolling list.
        list.quad(x_offset, HEADER_H - 1.0, CENTER_W, 1.0, theme.panel_border);

        // Header actions are real gameui keys laid out by an HStack. Clear All
        // uses the button's intrinsic (fit-content) width.
        let (clear_rect, close_rect) = header_button_rects(list, theme, x_offset);
        let input = InputState {
            mouse_x: self.cursor_pos.0 as f32,
            mouse_y: self.cursor_pos.1 as f32,
            ..Default::default()
        };
        let mut focus = FocusState::new();
        let mut ctx = DrawContext::new(list, &mut focus, theme, &input, CENTER_W, HEADER_H);
        if !is_empty {
            Button::new("Clear All").draw(clear_rect, &mut ctx);
        }
        close_key().draw(close_rect, &mut ctx);
    }

    fn update_hover(
        &mut self,
        notifications: &[StoredNotification],
        list: &mut DrawList,
        theme: &Theme,
        cx: f32,
        cy: f32,
    ) {
        self.hovered_card_id = None;
        self.hovered_clear_all = false;
        self.hovered_close = false;
        self.hovered_action = None;

        let (clear_rect, close_rect) = header_button_rects(list, theme, 0.0);
        if close_rect.contains(cx, cy) {
            self.hovered_close = true;
            return;
        }

        if !notifications.is_empty() && clear_rect.contains(cx, cy) {
            self.hovered_clear_all = true;
            return;
        }

        // Cards
        if cy < HEADER_H {
            return;
        }

        let mut y = HEADER_H + CARD_GAP - self.scroll_offset;
        for notif in notifications {
            let view = self.view(notif);
            let card_h = card::card_height(list, theme, &view, CARD_W, self.expand_t(notif.id));
            let rect = GRect::new(CARD_PADDING, y, CARD_W, card_h);
            if rect.contains(cx, cy) {
                self.hovered_card_id = Some(notif.id);
                if notif.timed_out {
                    // The pill stands in for the actions; it isn't one of them.
                    return;
                }
                self.hovered_action = card::action_rects(list, theme, &view, rect)
                    .iter()
                    .position(|r| r.contains(cx, cy))
                    .map(|i| (notif.id, i));
                return;
            }
            y += card_h + CARD_GAP;
        }
    }

    fn is_expand_animating(&self) -> bool {
        const SETTLED_EPSILON: f32 = 0.001;
        self.expand_states
            .values()
            .any(|t| *t > SETTLED_EPSILON && *t < 1.0 - SETTLED_EPSILON)
    }

    fn update_expand(
        &mut self,
        notifications: &[StoredNotification],
        list: &mut DrawList,
        theme: &Theme,
        dt: f32,
    ) {
        const EXPAND_SPEED: f32 = 6.0;

        for notif in notifications {
            let overflows = card::message_overflows(list, theme, &self.view(notif), CARD_W);
            let is_hovered = self.hovered_card_id == Some(notif.id);
            let target = if is_hovered && overflows { 1.0 } else { 0.0 };

            let t = self.expand_states.entry(notif.id).or_insert(0.0);
            if *t < target {
                *t = (*t + EXPAND_SPEED * dt).min(1.0);
            } else if *t > target {
                *t = (*t - EXPAND_SPEED * dt).max(0.0);
            }
        }
    }

    fn calculate_content_height(
        &self,
        notifications: &[StoredNotification],
        list: &mut DrawList,
        theme: &Theme,
    ) -> f32 {
        let mut h = CARD_GAP;
        for notif in notifications {
            let view = self.view(notif);
            h += card::card_height(list, theme, &view, CARD_W, self.expand_t(notif.id)) + CARD_GAP;
        }
        h
    }

    fn draw_scroll_bar(
        &self,
        list: &mut DrawList,
        theme: &Theme,
        x_offset: f32,
        content_y: f32,
        content_h: f32,
    ) {
        let total = self.content_height;
        if total <= 0.0 {
            return;
        }

        let thumb_ratio = (content_h / total).min(1.0);
        let thumb_h = (content_h * thumb_ratio).max(SCROLL_BAR_MIN_H);
        let scrollable = total - content_h;
        let thumb_y = if scrollable > 0.0 {
            content_y + (self.scroll_offset / scrollable) * (content_h - thumb_h)
        } else {
            content_y
        };

        // Forge's idle scrollbar thumb.
        let chrome = theme.chrome.scrollbar;
        let style = chrome.thumb[0];
        let rect = GRect::new(
            x_offset + CENTER_W - SCROLL_BAR_W - 2.0,
            thumb_y,
            SCROLL_BAR_W,
            thumb_h,
        );
        let mut painter = SurfacePainter::new(
            list,
            rect,
            rect.inset(style.border_widths.left),
            style.corner_radii,
            style,
            &chrome.thumb_insets[0],
            &[],
        );
        painter.paint_pre_content();
        painter.paint_post_content();
    }
}

/// Logical height of the panel in a window whose surface is `surface_h`
/// physical pixels tall: the window minus the top and bottom margins.
fn panel_height(surface_h: u32, scale: f64) -> f32 {
    (surface_h as f32 / scale as f32 - CENTER_MARGIN * 2.0).max(HEADER_H)
}

#[derive(Debug)]
pub enum CenterClick {
    Close,
    ClearAll,
    Action(i64, usize),
    CardBody(i64),
}

pub fn format_time_ago(created_at: DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(created_at);

    let secs = duration.num_seconds();
    if secs < 60 {
        return "just now".to_string();
    }

    let mins = duration.num_minutes();
    if mins == 1 {
        return "1 min ago".to_string();
    }
    if mins < 60 {
        return format!("{} min ago", mins);
    }

    let hours = duration.num_hours();
    if hours == 1 {
        return "1 hour ago".to_string();
    }
    if hours < 24 {
        return format!("{} hours ago", hours);
    }

    let days = duration.num_days();
    if days == 1 {
        return "yesterday".to_string();
    }
    format!("{} days ago", days)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{Action, NotificationPayload};
    use chrono::Duration;
    use wgpu_gameui::debug::LintConfig;
    use wgpu_gameui::{DebugReport, HeadlessGpu, shared_font_system, write_png};

    /// Panel height in tests; the window adds the margins around it.
    const TEST_HEIGHT: f32 = 500.0;

    fn window_rect() -> GRect {
        GRect::new(0.0, 0.0, CENTER_WINDOW_W, TEST_HEIGHT + CENTER_MARGIN * 2.0)
    }

    fn stored(id: i64, message: &str, actions: &[&str]) -> StoredNotification {
        let mut payload: NotificationPayload = serde_json::from_str("{}").unwrap();
        payload.title = format!("Stored notification {id}");
        payload.message = message.to_string();
        payload.source = "Tests".to_string();
        payload.status = "warning".to_string();
        payload.actions = actions
            .iter()
            .map(|label| Action {
                label: (*label).to_string(),
                url: String::new(),
                method: String::new(),
                headers: Default::default(),
                body: String::new(),
                open: false,
            })
            .collect();
        StoredNotification {
            id,
            payload,
            server_key: "test://server".to_string(),
            server_label: "Test server".to_string(),
            ongoing: false,
            last_notified_at: None,
            created_at: Utc::now(),
            timed_out: false,
            errored_actions: Default::default(),
        }
    }

    #[test]
    fn timed_out_card_shows_a_disabled_pill_that_cannot_be_clicked() {
        let mut notif = stored(1, "Approve the deploy?", &["Approve", "Reject"]);
        notif.timed_out = true;
        let notifications = [notif];
        let (mut list, mut state) = validate(&notifications, 0.0);

        let view = state.view(&notifications[0]);
        assert_eq!(view.actions.len(), 1);
        assert_eq!(view.actions[0].label, TIMED_OUT_LABEL);
        assert_eq!(view.actions[0].state, Some(ActionState::Disabled));

        let report = DebugReport::measured(&mut list, window_rect());
        assert!(
            report.node("Button \"Timed out\"").is_some(),
            "{}",
            report.to_text()
        );
        assert!(report.node("Button \"Approve\"").is_none());

        let theme = crate::ui::theme();
        let y = HEADER_H + CARD_GAP;
        let h = card::card_height(&mut list, &theme, &view, CARD_W, 0.0);
        let pill = card::action_rects(
            &mut list,
            &theme,
            &view,
            GRect::new(CARD_PADDING, y, CARD_W, h),
        )[0];
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            pill.x + 2.0,
            pill.y + 2.0,
        );
        assert_eq!(state.hovered_card_id, Some(1));
        assert_eq!(state.hovered_action, None);
    }

    #[test]
    fn timed_out_card_without_actions_shows_no_pill() {
        let mut notif = stored(1, "FYI", &[]);
        notif.timed_out = true;
        let state = CenterFrameState::new(TEST_HEIGHT);
        assert!(state.view(&notif).actions.is_empty());
    }

    fn validate(notifications: &[StoredNotification], scroll: f32) -> (DrawList, CenterFrameState) {
        let mut list = DrawList::with_font_system(shared_font_system());
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.scroll_offset = scroll;
        state.build_frame(&mut list, &crate::ui::theme(), notifications);
        // Scroll content intentionally has world-space bounds outside the screen;
        // viewport clipping remains validated separately.
        let lints = LintConfig {
            off_screen: false,
            ..LintConfig::default()
        };
        let report = DebugReport::measured(&mut list, window_rect()).with_lints(&lints);
        report.assert_clean();
        assert_eq!(list.dropped_degenerate(), 0, "{}", report.to_text());
        (list, state)
    }

    #[test]
    fn center_empty_frame_is_layout_clean() {
        let (mut list, _) = validate(&[], 0.0);
        let report = DebugReport::measured(&mut list, window_rect());
        assert!(report.node("center.panel").is_some());
        assert!(report.node("center.header").is_some());
    }

    #[test]
    fn clear_all_fixed_caption_is_not_ellipsized() {
        // A local notification, so the close key is the only Phosphor icon.
        let mut notif = stored(1, "Message", &[]);
        notif.server_key = crate::server::LOCAL_SERVER_KEY.to_string();
        let notifications = [notif];
        let (mut list, _) = validate(&notifications, 0.0);
        let report = DebugReport::measured(&mut list, window_rect());
        let clear_all = report.node("\"Clear All\"").expect("Clear All text node");
        assert!(report.node("Button \"Clear All\"").is_some());
        assert!(report.node("IconKey X").is_some(), "{}", report.to_text());
        assert_eq!(list.icons_msdf.len(), 1);
        assert!(
            !report.problems().iter().any(|problem| {
                matches!(problem, wgpu_gameui::debug::Problem::TextEllipsized { node, .. } if *node == clear_all.id)
            }),
            "{}",
            report.to_text()
        );
    }

    #[test]
    fn center_populated_and_scrolled_frames_are_layout_clean() {
        let notifications: Vec<_> = (1..=8)
            .map(|id| stored(
                id,
                "A long stored notification message that wraps and exercises the collapsed message viewport in the scrolling notification center.",
                if id == 1 { &["Open", "Dismiss"][..] } else { &[] },
            ))
            .collect();
        let (_, top) = validate(&notifications, 0.0);
        assert!(top.content_height > TEST_HEIGHT - HEADER_H);
        let (mut list, scrolled) = validate(&notifications, f32::MAX);
        assert!(scrolled.scroll_offset > 0.0);
        let report = DebugReport::measured(&mut list, window_rect());
        assert!(report.node("center.card.8").is_some());
    }

    #[test]
    fn center_reports_in_progress_card_expansion_as_animation() {
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        assert!(!state.is_expand_animating());

        state.expand_states.insert(1, 0.5);
        assert!(state.is_expand_animating());

        state.expand_states.insert(1, 1.0);
        assert!(!state.is_expand_animating());
    }

    /// Generates PNG plus text/JSON layout reports beneath
    /// `bin/daemon/target/ui-screenshots/center` for visual inspection.
    #[test]
    #[ignore = "writes a visual-inspection artifact and requires a wgpu adapter"]
    fn center_screenshot() {
        let Some(mut gpu) = HeadlessGpu::new() else {
            eprintln!("No headless wgpu adapter; skipping center screenshot");
            return;
        };
        // A live card from a server, a timed-out one, and a local one.
        let mut timed_out = stored(
            2,
            "A server closed this one's response window before anyone acted.",
            &["Approve", "Reject"],
        );
        timed_out.timed_out = true;
        let mut local = stored(
            3,
            "Long content wraps naturally inside the center panel without painting over the header or scrollbar.",
            &[],
        );
        local.server_key = crate::server::LOCAL_SERVER_KEY.to_string();
        let notifications = [
            stored(
                1,
                "An expanded-looking center card with action buttons.",
                &["Open", "Dismiss"],
            ),
            timed_out,
            local,
        ];
        let mut list = gpu.draw_list();
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &crate::ui::theme(), &notifications);
        let report = DebugReport::measured(&mut list, window_rect());
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/center");
        report.write_to_dir(output).expect("write center report");
        let window = window_rect();
        let size = (window.width as u32, window.height as u32);
        let pixels = gpu.capture_on(&list, size, wgpu_gameui::Srgb::TRANSPARENT);
        write_png(output.join("frame.png"), &pixels, size).expect("write center screenshot");
        println!("wrote {}", output.join("frame.png").display());
    }

    #[test]
    fn panel_shadow_fits_inside_the_window_margin() {
        let panel = GRect::new(CENTER_MARGIN, CENTER_MARGIN, CENTER_W, TEST_HEIGHT);
        let ink = card::popup_shadow(&crate::ui::theme()).ink_rect(panel);
        let window = window_rect();
        assert!(ink.x >= 0.0 && ink.y >= 0.0, "{ink:?}");
        assert!(ink.bottom() <= window.bottom(), "{ink:?}");
    }

    #[test]
    fn panel_height_is_logical_and_excludes_the_margins() {
        let window_h = TEST_HEIGHT + CENTER_MARGIN * 2.0;
        assert_eq!(panel_height(window_h as u32, 1.0), TEST_HEIGHT);
        assert_eq!(panel_height((window_h * 2.0) as u32, 2.0), TEST_HEIGHT);
    }

    #[test]
    fn fully_closed_panel_slides_its_shadow_out_of_the_window() {
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 0.0;
        let ink = card::popup_shadow(&crate::ui::theme()).ink_rect(GRect::new(
            CENTER_MARGIN + state.slide_offset(),
            CENTER_MARGIN,
            CENTER_W,
            TEST_HEIGHT,
        ));
        assert!(ink.x >= window_rect().right(), "{ink:?}");
    }

    #[test]
    fn test_format_time_ago_just_now() {
        let now = Utc::now();
        assert_eq!(format_time_ago(now), "just now");
        assert_eq!(format_time_ago(now - Duration::seconds(30)), "just now");
        assert_eq!(format_time_ago(now - Duration::seconds(59)), "just now");
    }

    #[test]
    fn test_format_time_ago_minutes() {
        let now = Utc::now();
        assert_eq!(format_time_ago(now - Duration::minutes(1)), "1 min ago");
        assert_eq!(format_time_ago(now - Duration::minutes(5)), "5 min ago");
        assert_eq!(format_time_ago(now - Duration::minutes(59)), "59 min ago");
    }

    #[test]
    fn test_format_time_ago_hours() {
        let now = Utc::now();
        assert_eq!(format_time_ago(now - Duration::hours(1)), "1 hour ago");
        assert_eq!(format_time_ago(now - Duration::hours(23)), "23 hours ago");
    }

    #[test]
    fn test_format_time_ago_days() {
        let now = Utc::now();
        assert_eq!(format_time_ago(now - Duration::days(1)), "yesterday");
        assert_eq!(format_time_ago(now - Duration::days(2)), "2 days ago");
        assert_eq!(format_time_ago(now - Duration::days(30)), "30 days ago");
    }
}
