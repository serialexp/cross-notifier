// Notification center panel (wgpu-gameui DrawList).
// A persistent side panel displaying stored notifications with scroll, dismiss, and actions.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use wgpu_gameui::layout::{CrossAlign, HStack, LayoutNode, Rect as GRect};
use wgpu_gameui::{
    Button, DrawContext, DrawList, FocusState, FontHandle, Icon, InputState, PhosphorIcon,
    StyleResolver, TextBlock, Theme, WrapMode,
};

use crate::card::{self, FONT_SIZE, LINE_H};
use crate::gpu::WindowSurface;
use crate::store::{SharedStore, StoredNotification};
use crate::ui::UiHost;

// Layout constants (matching Go daemon)
pub const CENTER_W: f32 = 340.0;
const HEADER_H: f32 = 40.0;
const CARD_GAP: f32 = 8.0;
const CARD_PADDING: f32 = 10.0;
const SCROLL_SPEED: f32 = 28.0;
const SCROLL_BAR_W: f32 = 6.0;
const SCROLL_BAR_MIN_H: f32 = 24.0;
const SLIDE_DURATION_MS: f32 = 200.0;
const CARD_RADIUS: f32 = 6.0;
const BTN_RADIUS: f32 = 4.0;

// Colors
const PANEL_BG: [f32; 4] = [0.078, 0.078, 0.098, 0.92];
const HEADER_TEXT: [f32; 4] = [1.0, 1.0, 1.0, 1.0];
const MUTED_TEXT: [f32; 4] = [0.5, 0.5, 0.5, 1.0];
const CARD_BG: [f32; 4] = [0.15, 0.15, 0.17, 0.92];
const CARD_BG_HOVER: [f32; 4] = [0.20, 0.20, 0.24, 0.92];
const TEXT_COLOR: [f32; 4] = [0.95, 0.95, 0.95, 1.0];
const CLEAR_BTN_BG: [f32; 4] = [0.25, 0.25, 0.28, 1.0];
const CLEAR_BTN_HOVER: [f32; 4] = [0.5, 0.3, 0.3, 1.0];
const CLOSE_BTN_HOVER: [f32; 4] = [0.35, 0.35, 0.38, 1.0];
const SCROLL_BAR_COLOR: [f32; 4] = [0.4, 0.4, 0.4, 0.5];
const EMPTY_TEXT: [f32; 4] = [0.4, 0.4, 0.4, 1.0];
const HEADER_BUTTON_H: f32 = 24.0;
const CLOSE_BUTTON_W: f32 = 24.0;
const HEADER_BUTTON_GAP: f32 = 8.0;

fn header_theme(font: &FontHandle) -> Theme {
    let mut theme = Theme::default();
    theme.font = Some(font.clone());
    theme.font_size = FONT_SIZE;
    theme.padding = 8.0;
    theme.button_height = HEADER_BUTTON_H;
    theme.button = CLEAR_BTN_BG;
    theme.button_hover = CLEAR_BTN_HOVER;
    theme.button_pressed = CLEAR_BTN_HOVER;
    theme.button_border = [0.0; 4];
    theme.border_width = 0.0;
    theme.border_radius = BTN_RADIUS;
    theme.text = HEADER_TEXT;
    theme.animation_duration = 0.0;
    theme
}

fn header_button_rects(list: &mut DrawList, font: &FontHandle, x_offset: f32) -> (GRect, GRect) {
    let theme = header_theme(font);
    let clear_size = Button::new("Clear All").intrinsic_size(list, &StyleResolver::new(&theme));
    let layout = HStack::new(HEADER_BUTTON_GAP)
        .child_fill(HEADER_BUTTON_H)
        .child(clear_size.0, clear_size.1)
        .align(CrossAlign::Center)
        .child(CLOSE_BUTTON_W, HEADER_BUTTON_H)
        .align(CrossAlign::Center)
        .layout(GRect::new(x_offset, 0.0, CENTER_W - 8.0, HEADER_H));
    (layout.get(2), layout.get(3))
}

// Action-button geometry + styling is shared with the popup toast; see `card`.
use card::{ACTION_BTN_BG, ACTION_BTN_GAP, ACTION_BTN_H, ACTION_BTN_HOVER, ACTION_BTN_PAD_X};

/// Convert a linear [f32;4] color (0..1) to 8-bit RGBA for a `TextBlock`.
fn text_rgba(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[3] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Single-line ellipsized text block in the UI font.
fn line_block(
    font: &FontHandle,
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
) -> TextBlock {
    let c = text_rgba(color);
    TextBlock::new(text, x, y)
        .with_size(FONT_SIZE)
        .with_max_width(max_w)
        .with_rgba(c[0], c[1], c[2], c[3])
        .with_ellipsis()
        .with_font(font.clone())
}

/// Stable atlas key for a stored notification's icon.
fn icon_key(id: i64) -> String {
    format!("center-{id}")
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

    /// Build the exact frame consumed by the live renderer without requiring a
    /// window or surface, making it usable by CPU layout checks and screenshots.
    fn build_frame(
        &mut self,
        list: &mut DrawList,
        font: &FontHandle,
        notifications: &[StoredNotification],
    ) {
        let slide_offset = (1.0 - self.slide_t) * CENTER_W;
        let content_y = HEADER_H;
        let content_h = self.panel_h - HEADER_H;

        // The panel owns scroll content whose logical bounds exceed the visible
        // viewport, so name the aggregate without declaring the viewport as a
        // hard allocation boundary.
        list.push_debug_scope("center.panel");
        list.quad(slide_offset, 0.0, CENTER_W, self.panel_h, PANEL_BG);
        list.push_debug_scope_rect(
            "center.header",
            GRect::new(slide_offset, 0.0, CENTER_W, HEADER_H),
        );
        self.draw_header(list, font, slide_offset, CENTER_W, notifications.is_empty());
        list.pop_debug_scope();

        if notifications.is_empty() {
            let text = "No notifications";
            let tw = card::measure_w(list, text);
            let tx = slide_offset + (CENTER_W - tw) * 0.5;
            let ty = content_y + content_h * 0.4;
            list.text(line_block(font, text, tx, ty, CENTER_W, EMPTY_TEXT));
        } else {
            self.content_height = self.calculate_content_height(notifications, list);
            let max_scroll = (self.content_height - content_h).max(0.0);
            self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

            list.push_clip_viewport(GRect::new(slide_offset, content_y, CENTER_W, content_h));
            let mut y = content_y - self.scroll_offset;
            for notification in notifications {
                let expand_t = self
                    .expand_states
                    .get(&notification.id)
                    .copied()
                    .unwrap_or(0.0);
                let eased = expand_t * expand_t * (3.0 - 2.0 * expand_t);
                let card_h = self.center_card_height(
                    list,
                    notification,
                    self.icon_ids.contains(&notification.id),
                    eased,
                );
                list.push_debug_scope_rect(
                    format!("center.card.{}", notification.id),
                    GRect::new(
                        slide_offset + CARD_PADDING,
                        y,
                        CENTER_W - CARD_PADDING * 2.0,
                        card_h,
                    ),
                );
                self.draw_center_card(
                    list,
                    font,
                    slide_offset + CARD_PADDING,
                    y,
                    CENTER_W - CARD_PADDING * 2.0,
                    notification,
                );
                list.pop_debug_scope();
                y += card_h + CARD_GAP;
            }
            list.pop_clip();

            if self.content_height > content_h {
                list.push_debug_scope("center.scrollbar");
                self.draw_scroll_bar(list, slide_offset, content_y, content_h);
                list.pop_debug_scope();
            }
        }
        list.pop_debug_scope();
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
        let panel_h = surface.size.1 as f32;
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

    pub fn on_cursor_moved(&mut self, x: f64, y: f64) {
        self.frame.cursor_pos = (x, y);
    }

    pub fn on_cursor_left(&mut self) {
        self.frame.cursor_pos = (-1.0, -1.0);
    }

    pub fn on_scroll(&mut self, delta_y: f32) {
        self.frame.scroll_offset -= delta_y * SCROLL_SPEED;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let visible_h = self.surface.size.1 as f32 - HEADER_H;
        let max = (self.frame.content_height - visible_h).max(0.0);
        self.frame.scroll_offset = self.frame.scroll_offset.clamp(0.0, max);
    }

    /// Returns the clicked element, if any.
    pub fn on_click(&self, _store: &SharedStore) -> Option<CenterClick> {
        let (cx, cy) = self.frame.cursor_pos;
        let slide_offset = (1.0 - self.frame.slide_t) * CENTER_W;
        let cx = cx as f32 - slide_offset;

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
    pub fn build(&mut self, list: &mut DrawList, font: &FontHandle, store: &SharedStore, dt: f32) {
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

        let slide_offset = (1.0 - self.frame.slide_t) * CENTER_W;
        self.frame.panel_h = self.surface.size.1 as f32;

        let store_guard = store.read().unwrap();
        let notifications = store_guard.list();
        let (cx, cy) = self.frame.cursor_pos;
        self.frame.update_hover(
            notifications,
            list,
            font,
            cx as f32 - slide_offset,
            cy as f32,
        );
        self.frame.update_expand(notifications, list, dt);
        self.frame.build_frame(list, font, notifications);
    }
}

impl CenterFrameState {
    fn draw_header(
        &self,
        list: &mut DrawList,
        font: &FontHandle,
        x_offset: f32,
        panel_w: f32,
        is_empty: bool,
    ) {
        // Title
        let title = "Notifications";
        let tx = x_offset + CARD_PADDING;
        let ty = (HEADER_H - LINE_H) * 0.5;
        list.text(line_block(font, title, tx, ty, panel_w, HEADER_TEXT));

        // Header actions are real gameui buttons laid out by an HStack. Clear All
        // uses the button's intrinsic (fit-content) width; the icon-only close
        // button keeps a compact fixed square allocation.
        let (clear_rect, close_rect) = header_button_rects(list, font, x_offset);
        let input = InputState {
            mouse_x: self.cursor_pos.0 as f32,
            mouse_y: self.cursor_pos.1 as f32,
            ..Default::default()
        };
        let mut focus = FocusState::new();

        if !is_empty {
            let theme = header_theme(font);
            let mut ctx = DrawContext::new(list, &mut focus, &theme, &input, panel_w, HEADER_H);
            Button::new("Clear All").draw(clear_rect, &mut ctx);
        }

        let mut close_theme = header_theme(font);
        // Match the panel while idle so the button has valid chrome without a
        // visible tile; hover still reveals the affordance.
        close_theme.button = PANEL_BG;
        close_theme.button_hover = CLOSE_BTN_HOVER;
        close_theme.button_pressed = CLOSE_BTN_HOVER;
        {
            let mut ctx =
                DrawContext::new(list, &mut focus, &close_theme, &input, panel_w, HEADER_H);
            Button::new("").draw(close_rect, &mut ctx);
        }
        let icon_rect = GRect::new(
            close_rect.x + 4.0,
            close_rect.y + 4.0,
            close_rect.width - 8.0,
            close_rect.height - 8.0,
        );
        Icon::new(PhosphorIcon::X)
            .tint(HEADER_TEXT)
            .draw(icon_rect, list);
    }

    fn update_hover(
        &mut self,
        notifications: &[StoredNotification],
        list: &mut DrawList,
        font: &FontHandle,
        cx: f32,
        cy: f32,
    ) {
        self.hovered_card_id = None;
        self.hovered_clear_all = false;
        self.hovered_close = false;
        self.hovered_action = None;

        let (clear_rect, close_rect) = header_button_rects(list, font, 0.0);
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

        let mut y = HEADER_H - self.scroll_offset;
        for notif in notifications {
            let has_icon = self.icon_ids.contains(&notif.id);
            let expand_t = self.expand_states.get(&notif.id).copied().unwrap_or(0.0);
            let eased = expand_t * expand_t * (3.0 - 2.0 * expand_t);
            let card_h = self.center_card_height(list, notif, has_icon, eased);
            let card_w = CENTER_W - CARD_PADDING * 2.0;

            if cy >= y && cy < y + card_h && cx >= CARD_PADDING && cx < CARD_PADDING + card_w {
                self.hovered_card_id = Some(notif.id);

                // Action buttons
                if !notif.payload.actions.is_empty() {
                    let actions_y = y + card_h - CARD_PADDING - ACTION_BTN_H;
                    let mut ax = CARD_PADDING + card::STATUS_BAR_W + CARD_PADDING;
                    for (i, action) in notif.payload.actions.iter().enumerate() {
                        let btn_w = card::measure_w(list, &action.label) + ACTION_BTN_PAD_X * 2.0;
                        if cx >= ax
                            && cx <= ax + btn_w
                            && cy >= actions_y
                            && cy <= actions_y + ACTION_BTN_H
                        {
                            self.hovered_action = Some((notif.id, i));
                            return;
                        }
                        ax += btn_w + ACTION_BTN_GAP;
                    }
                }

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
        dt: f32,
    ) {
        const EXPAND_SPEED: f32 = 6.0;

        for notif in notifications {
            let has_icon = self.icon_ids.contains(&notif.id);
            let overflows = card::message_overflows(list, &notif.payload.message, has_icon);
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

    fn center_card_height(
        &self,
        list: &mut DrawList,
        notif: &StoredNotification,
        has_icon: bool,
        expand_t: f32,
    ) -> f32 {
        let base = card::card_height(list, &notif.payload.message, has_icon, expand_t);
        // Add space for action buttons if present
        if notif.payload.actions.is_empty() {
            base
        } else {
            base + ACTION_BTN_H + card::SECTION_GAP
        }
    }

    fn calculate_content_height(
        &self,
        notifications: &[StoredNotification],
        list: &mut DrawList,
    ) -> f32 {
        let mut h = 0.0;
        for notif in notifications {
            let has_icon = self.icon_ids.contains(&notif.id);
            let expand_t = self.expand_states.get(&notif.id).copied().unwrap_or(0.0);
            let eased = expand_t * expand_t * (3.0 - 2.0 * expand_t);
            h += self.center_card_height(list, notif, has_icon, eased) + CARD_GAP;
        }
        h
    }

    fn draw_center_card(
        &self,
        list: &mut DrawList,
        font: &FontHandle,
        x: f32,
        y: f32,
        card_w: f32,
        notif: &StoredNotification,
    ) -> f32 {
        let has_icon = self.icon_ids.contains(&notif.id);
        let expand_t = self.expand_states.get(&notif.id).copied().unwrap_or(0.0);
        let eased = expand_t * expand_t * (3.0 - 2.0 * expand_t);
        let h = self.center_card_height(list, notif, has_icon, eased);
        let is_hovered = self.hovered_card_id == Some(notif.id);

        // Card background
        let bg = if is_hovered { CARD_BG_HOVER } else { CARD_BG };
        list.rounded_rect(GRect::new(x, y, card_w, h), CARD_RADIUS, bg);

        // Status bar (left edge). Draw the visible strip directly instead of a
        // wider rounded underlay masked by background geometry.
        list.rounded_rect(
            GRect::new(x, y, card::STATUS_BAR_W, h),
            card::STATUS_BAR_W * 0.5,
            card::status_color(&notif.payload.status),
        );

        // Icon
        let content_x = x + card::STATUS_BAR_W + CARD_PADDING;
        let icon_space = if has_icon {
            list.icon(
                &icon_key(notif.id),
                content_x,
                y + CARD_PADDING,
                card::ICON_SIZE,
                card::ICON_SIZE,
            );
            card::ICON_SIZE + 8.0
        } else {
            0.0
        };

        let tx = content_x + icon_space;
        let max_text_w = card_w - CARD_PADDING * 2.0 - card::STATUS_BAR_W - icon_space;
        let mut ty = y + CARD_PADDING;

        // Title
        list.text(line_block(
            font,
            &notif.payload.title,
            tx,
            ty,
            max_text_w,
            TEXT_COLOR,
        ));
        ty += LINE_H + card::SECTION_GAP;

        // Message with expand — one wrapped block, vertically clipped to reveal height.
        let message = &notif.payload.message;
        if !message.trim().is_empty() {
            let (_, full_h) = list.measure_text(message, FONT_SIZE, Some(max_text_w));
            let total_lines = (full_h / LINE_H).round().max(1.0);
            let collapsed = total_lines.min(2.0);
            let msg_lines = collapsed + (total_lines - collapsed) * eased;
            let msg_h = msg_lines * LINE_H;

            let c = text_rgba(TEXT_COLOR);
            list.push_clip_viewport(GRect::new(tx, ty, max_text_w, msg_h));
            list.text(
                TextBlock::new(message, tx, ty)
                    .with_size(FONT_SIZE)
                    .with_max_width(max_text_w)
                    .with_wrap(WrapMode::WordOrGlyph)
                    .with_rgba(c[0], c[1], c[2], c[3])
                    .with_font(font.clone()),
            );
            list.pop_clip();
            ty += msg_h;
        }
        ty += card::SECTION_GAP;

        // Source + time ago
        let source_line = format_source_line(notif);
        list.text(line_block(
            font,
            &source_line,
            tx,
            ty,
            max_text_w,
            MUTED_TEXT,
        ));

        // Action buttons
        if !notif.payload.actions.is_empty() {
            let actions_y = y + h - CARD_PADDING - ACTION_BTN_H;
            let mut ax = tx;
            for (i, action) in notif.payload.actions.iter().enumerate() {
                let btn_w = card::measure_w(list, &action.label) + ACTION_BTN_PAD_X * 2.0;
                let btn_bg = if self.hovered_action == Some((notif.id, i)) {
                    ACTION_BTN_HOVER
                } else {
                    ACTION_BTN_BG
                };
                list.rounded_rect(
                    GRect::new(ax, actions_y, btn_w, ACTION_BTN_H),
                    BTN_RADIUS,
                    btn_bg,
                );
                list.text(line_block(
                    font,
                    &action.label,
                    ax + ACTION_BTN_PAD_X,
                    actions_y + (ACTION_BTN_H - LINE_H) * 0.5,
                    btn_w - ACTION_BTN_PAD_X,
                    TEXT_COLOR,
                ));
                ax += btn_w + ACTION_BTN_GAP;
            }
        }

        h
    }

    fn draw_scroll_bar(&self, list: &mut DrawList, x_offset: f32, content_y: f32, content_h: f32) {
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

        let bar_x = x_offset + CENTER_W - SCROLL_BAR_W - 2.0;
        list.rounded_rect(
            GRect::new(bar_x, thumb_y, SCROLL_BAR_W, thumb_h),
            SCROLL_BAR_W * 0.5,
            SCROLL_BAR_COLOR,
        );
    }
}

#[derive(Debug)]
pub enum CenterClick {
    Close,
    ClearAll,
    Action(i64, usize),
    CardBody(i64),
}

fn format_source_line(notif: &StoredNotification) -> String {
    let time_ago = format_time_ago(notif.created_at);
    if notif.payload.source.is_empty() {
        format!("{} - {}", notif.server_label, time_ago)
    } else {
        format!("{} - {}", notif.payload.source, time_ago)
    }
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
    use wgpu_gameui::{DebugReport, HeadlessGpu, load_font_bytes, shared_font_system, write_png};

    const TEST_HEIGHT: f32 = 500.0;

    fn test_font() -> FontHandle {
        load_font_bytes(
            &shared_font_system(),
            include_bytes!("../fonts/Hack-Regular.ttf"),
        )
        .expect("embedded test font must load")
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
            server_label: "Test server".to_string(),
            created_at: Utc::now(),
        }
    }

    fn validate(notifications: &[StoredNotification], scroll: f32) -> (DrawList, CenterFrameState) {
        let mut list = DrawList::with_font_system(shared_font_system());
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.scroll_offset = scroll;
        state.build_frame(&mut list, &test_font(), notifications);
        // Scroll content intentionally has world-space bounds outside the screen;
        // viewport clipping remains validated separately.
        let lints = LintConfig {
            off_screen: false,
            ..LintConfig::default()
        };
        let report = DebugReport::measured(&mut list, GRect::new(0.0, 0.0, CENTER_W, TEST_HEIGHT))
            .with_lints(&lints);
        report.assert_clean();
        assert_eq!(list.dropped_degenerate(), 0, "{}", report.to_text());
        (list, state)
    }

    #[test]
    fn center_empty_frame_is_layout_clean() {
        let (mut list, _) = validate(&[], 0.0);
        let report = DebugReport::measured(&mut list, GRect::new(0.0, 0.0, CENTER_W, TEST_HEIGHT));
        assert!(report.node("center.panel").is_some());
        assert!(report.node("center.header").is_some());
    }

    #[test]
    fn clear_all_fixed_caption_is_not_ellipsized() {
        let notifications = [stored(1, "Message", &[])];
        let (mut list, _) = validate(&notifications, 0.0);
        let report = DebugReport::measured(&mut list, GRect::new(0.0, 0.0, CENTER_W, TEST_HEIGHT));
        let clear_all = report.node("\"Clear All\"").expect("Clear All text node");
        assert!(report.node("Button \"Clear All\"").is_some());
        assert!(report.node("Button").is_some());
        assert!(report.node("Icon").is_some());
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
        let report = DebugReport::measured(&mut list, GRect::new(0.0, 0.0, CENTER_W, TEST_HEIGHT));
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
        let notifications = [
            stored(
                1,
                "An expanded-looking center card with action buttons.",
                &["Open", "Dismiss"],
            ),
            stored(
                2,
                "A second notification demonstrates the normal card spacing.",
                &[],
            ),
            stored(
                3,
                "Long content wraps naturally inside the center panel without painting over the header or scrollbar.",
                &[],
            ),
        ];
        let mut list = gpu.draw_list();
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &test_font(), &notifications);
        let report = DebugReport::measured(&mut list, GRect::new(0.0, 0.0, CENTER_W, TEST_HEIGHT));
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/center");
        report.write_to_dir(output).expect("write center report");
        let pixels = gpu.capture_on(
            &list,
            (CENTER_W as u32, TEST_HEIGHT as u32),
            wgpu::Color::TRANSPARENT,
        );
        write_png(
            output.join("frame.png"),
            &pixels,
            (CENTER_W as u32, TEST_HEIGHT as u32),
        )
        .expect("write center screenshot");
        println!("wrote {}", output.join("frame.png").display());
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
