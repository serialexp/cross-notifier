// Notification center panel (wgpu-gameui DrawList), in the Forge style.
//
// A side panel holding stored notifications, after the redesign's
// `Center.dc.html`: a dark sheet with a raised header (title, count,
// Clear All, close), a sunken scrolling body of cards, and an empty state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use wgpu_gameui::color::{hex, rgba8};
use wgpu_gameui::layout::{CrossAlign, HStack, LayoutNode, Rect as GRect};
use wgpu_gameui::{
    Background, BoxShadow, Button, CornerRadii, DrawContext, DrawList, EdgeWidths, FocusState,
    GradientAxis, IconKey, Ink, InputState, PhosphorIcon, QuadStyle, StyleKey, StyleResolver,
    SurfacePainter, TextAlign, TextSize, Theme, Toggle, Tone, Weight, WrapMode,
};

use crate::card::{self, ArrivalList, ArrivalRow, CardAction, CardKind, CardPaint, CardView};
use crate::gpu::WindowSurface;
use crate::icon::{IconBacking, IconCache};
use crate::notification::ActionState;
use crate::repeats::{self, Group, RepeatKey};
use crate::store::{SharedStore, StoredNotification};
use crate::ui::UiHost;

pub const CENTER_W: f32 = 340.0;
/// Transparent margin left of, above and below the panel, so its drop shadow
/// has room inside the window (the right edge sits against the screen edge).
/// Same as the popup's.
pub const CENTER_MARGIN: f32 = card::MARGIN;
/// Center window width: the panel plus its left margin.
pub const CENTER_WINDOW_W: f32 = CENTER_W + CENTER_MARGIN;
/// The panel's hairline border.
const BORDER: f32 = 1.0;
/// The header's height, its bottom border included.
const HEADER_H: f32 = 40.0;
/// Header padding: 12 px on the left, 8 px on the right, 8 px between items.
const HEADER_PAD_L: f32 = 12.0;
const HEADER_PAD_R: f32 = 8.0;
const HEADER_GAP: f32 = 8.0;
/// The header's title size.
const HEADER_TITLE_SIZE: f32 = 12.0;
/// The header's Clear All key: an 11 px label with 3 px / 10 px padding.
const CLEAR_KEY_H: f32 = 23.0;
/// The header's close key face.
const HEADER_CLOSE_SIZE: f32 = 22.0;
/// Top of the scrolling body, in panel space.
const BODY_Y: f32 = BORDER + HEADER_H;
/// Padding around the cards, and the gap between them.
const BODY_PAD: f32 = 8.0;
const CARD_GAP: f32 = 6.0;
/// Left edge and width of a card.
const CARD_X: f32 = BORDER + BODY_PAD;
const CARD_W: f32 = CENTER_W - BORDER * 2.0 - BODY_PAD * 2.0;
const SCROLL_SPEED: f32 = 28.0;
const SCROLL_BAR_W: f32 = 6.0;
const SCROLL_BAR_MIN_H: f32 = 24.0;
const SLIDE_DURATION_MS: f32 = 200.0;

/// The empty state: a 28 px glyph, a title and a hint, 10 px apart, centred
/// in the body above 120 px of bottom padding.
const EMPTY_ICON: f32 = 28.0;
const EMPTY_GAP: f32 = 10.0;
const EMPTY_PAD_X: f32 = 32.0;
const EMPTY_PAD_B: f32 = 120.0;
const EMPTY_HINT_W: f32 = 210.0;
const EMPTY_HINT_LEADING: f32 = 1.5;
const EMPTY_TITLE: &str = "No notifications";
const EMPTY_HINT: &str = "Notifications that expire land here until you clear them.";
const EMPTY_DND_HINT: &str =
    "Popups are held while do not disturb is on. Anything new still lands here.";

/// The do-not-disturb footer: 36 px, its 1 px top border included, with
/// 12 px / 10 px side padding and 8 px between the label, note and switch.
const FOOTER_H: f32 = 36.0;
const FOOTER_PAD_L: f32 = 12.0;
const FOOTER_PAD_R: f32 = 10.0;
const FOOTER_GAP: f32 = 8.0;
/// The footer's mono note while do not disturb is on.
const FOOTER_NOTE_SIZE: f32 = 9.5;
const FOOTER_LABEL: &str = "Do not disturb";
const FOOTER_DND_NOTE: &str = "popups held · still stored";

/// The panel's drop shadow, cast to the left. The design's `-12px 0 30px`
/// needs ~57 px of empty window; this keeps its colour but tightens it to fit
/// inside [`CENTER_MARGIN`].
const PANEL_SHADOW_X: f32 = -4.0;
const PANEL_SHADOW_BLUR: f32 = 8.0;

/// A collapsed group's edges peeking out below its card: two 10 px sheets,
/// their bottoms 4 px and 8 px under the card, inset 5 px and 10 px. The
/// group takes the extra 8 px.
const GROUP_PEEK: f32 = 8.0;
const PEEK_H: f32 = 10.0;
/// Inset, drop below the card, and fill of each sheet, back one first.
const PEEKS: [(f32, f32, u32); 2] = [(10.0, 8.0, 0x151a1d), (5.0, 4.0, 0x1b2024)];

/// Caption of the disabled pill that replaces a timed-out card's actions.
const TIMED_OUT_LABEL: &str = "Timed out";

fn close_key() -> IconKey {
    IconKey::new(PhosphorIcon::X, HEADER_CLOSE_SIZE).tone(Tone::Ghost)
}

fn shadow(x: f32, y: f32, blur: f32, color: [f32; 4], inset: bool) -> BoxShadow {
    BoxShadow {
        offset: [x, y],
        blur,
        spread: 0.0,
        color,
        inset,
    }
}

fn gradient(top: u32, bottom: u32) -> Background {
    Background::LinearGradient {
        start: hex(top),
        end: hex(bottom),
        axis: GradientAxis::Vertical,
    }
}

/// A flat surface: a gradient with an optional border on some edges.
fn surface(background: Background, borders: EdgeWidths, border_color: u32) -> QuadStyle {
    QuadStyle {
        background,
        border_widths: borders,
        border_color: hex(border_color),
        corner_radii: CornerRadii::default(),
    }
}

fn panel_shadows() -> [BoxShadow; 2] {
    [
        shadow(
            PANEL_SHADOW_X,
            0.0,
            PANEL_SHADOW_BLUR,
            rgba8([0, 0, 0], 0.5),
            false,
        ),
        shadow(1.0, 0.0, 0.0, rgba8([255, 255, 255], 0.05), true),
    ]
}

/// Rects of the header's Clear All and close keys, for a panel whose left
/// edge is at `x_offset`.
fn header_button_rects(list: &mut DrawList, theme: &Theme, x_offset: f32) -> (GRect, GRect) {
    let overlay = card::key_overlay(CLEAR_KEY_H);
    let s = StyleResolver::with_overlay(theme, &overlay);
    let clear_size = Button::new("Clear All").intrinsic_size(list, &s);
    let [close_w, close_h] = close_key().outer_size(&StyleResolver::new(theme));
    let left = x_offset + BORDER + HEADER_PAD_L;
    let layout = HStack::new(HEADER_GAP)
        .child_fill(clear_size.1)
        .child(clear_size.0, clear_size.1)
        .align(CrossAlign::Center)
        .child(close_w, close_h)
        .align(CrossAlign::Center)
        .layout(GRect::new(
            left,
            BORDER,
            x_offset + CENTER_W - BORDER - HEADER_PAD_R - left,
            // The bottom border sits below the centred content.
            HEADER_H - 1.0,
        ));
    (layout.get(2), layout.get(3))
}

/// Top of the footer (its top border), in panel space.
fn footer_y(panel_h: f32) -> f32 {
    panel_h - BORDER - FOOTER_H
}

/// Rect of the footer's do-not-disturb switch, right-aligned and centred
/// below the footer's top border.
fn dnd_switch_rect(theme: &Theme, x_offset: f32, panel_h: f32) -> GRect {
    let s = StyleResolver::new(theme);
    let (w, h) = (
        s.scalar(StyleKey::SwitchWidth),
        s.scalar(StyleKey::SwitchHeight),
    );
    let content_y = footer_y(panel_h) + 1.0;
    GRect::new(
        x_offset + CENTER_W - BORDER - FOOTER_PAD_R - w,
        content_y + (FOOTER_H - 1.0 - h) * 0.5,
        w,
        h,
    )
}

/// Paint the sheets peeking out below a collapsed group's card at `card`.
fn draw_peeks(list: &mut DrawList, card: GRect) {
    for (inset, drop, fill) in PEEKS {
        let bottom = card.bottom() + drop;
        card::paint_surface(
            list,
            GRect::new(
                card.x + inset,
                bottom - PEEK_H,
                card.width - inset * 2.0,
                PEEK_H,
            ),
            surface(
                Background::Solid(hex(fill)),
                EdgeWidths::uniform(BORDER),
                0x030405,
            ),
            &[
                shadow(0.0, 2.0, 4.0, rgba8([0, 0, 0], 0.55), false),
                shadow(0.0, 1.0, 0.0, rgba8([255, 255, 255], 0.04), true),
            ],
            |_| {},
        );
    }
}

/// A message on one line, for a group's list of arrivals.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Smoothstep easing for the hover-expand animation.
fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// The design's carved text: a hard black edge one pixel above the glyphs.
fn carve(block: wgpu_gameui::TextBlock) -> wgpu_gameui::TextBlock {
    block.with_shadow(0, 0, 0, 128, 0.0, -1.0, 0.0)
}

/// Draw an empty state (a glyph, a title and a hint, centred) in the body
/// area `body`.
fn draw_empty_state(
    list: &mut DrawList,
    s: &StyleResolver,
    body: GRect,
    icon: PhosphorIcon,
    title: &str,
    hint: &str,
) {
    let title_block = |x: f32, y: f32| {
        carve(
            s.sans_block(title, x, y, TextSize::Menu, Ink::Tab)
                .with_max_width(body.width),
        )
    };
    let hint_size = s.text_size(TextSize::Dense);
    let hint_w = EMPTY_HINT_W.min(body.width - EMPTY_PAD_X * 2.0).max(1.0);
    let hint_block = |x: f32, y: f32| {
        s.sans_block(hint, x, y, TextSize::Dense, Ink::Muted)
            .with_line_height(hint_size * EMPTY_HINT_LEADING)
            .with_max_width(hint_w)
            .with_wrap(WrapMode::WordOrGlyph)
            .with_align(TextAlign::Center)
    };
    let (title_w, title_h) = list.measure_block(&title_block(0.0, 0.0));
    let hint_h = list.measure_block(&hint_block(0.0, 0.0)).1;
    let total = EMPTY_ICON + EMPTY_GAP + title_h + EMPTY_GAP + hint_h;

    let center_x = body.x + body.width * 0.5;
    let mut y = body.y + ((body.height - EMPTY_PAD_B - total) * 0.5).max(0.0);
    let icon_rect = GRect::new(center_x - EMPTY_ICON * 0.5, y, EMPTY_ICON, EMPTY_ICON);
    // A hard shadow one pixel above, like the carved text.
    list.phosphor_icon(
        GRect::new(icon_rect.x, icon_rect.y - 1.0, EMPTY_ICON, EMPTY_ICON),
        icon,
        rgba8([0, 0, 0], 0.6),
    );
    list.phosphor_icon(icon_rect, icon, s.ink(Ink::Empty));
    y += EMPTY_ICON + EMPTY_GAP;
    list.text(title_block(center_x - title_w * 0.5, y));
    y += title_h + EMPTY_GAP;
    list.text(hint_block(center_x - hint_w * 0.5, y));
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
    /// The pointer is over the footer's do-not-disturb switch.
    hovered_dnd: bool,
    hovered_action: Option<(i64, usize)>,
    /// The pointer is over the hovered card's × key.
    hovered_dismiss: bool,
    /// Every arrival of the hovered card (just its own ID when it never
    /// repeated), which its × key and Dismiss All remove.
    hovered_group: Vec<i64>,
    /// The hovered card's repeat key, when it stands for several arrivals.
    hovered_key: Option<RepeatKey>,
    /// The pointer is over an expanded group's Dismiss All / Show less key.
    hovered_dismiss_all: bool,
    hovered_show_less: bool,
    /// The listed arrival whose × key the pointer is over.
    hovered_arrival: Option<i64>,
    /// What a click on the hovered card's body does: a collapsed group
    /// opens, and a card with nothing left to act on goes away. The rest
    /// go through their × key, as on the popup.
    hovered_body_click: Option<CenterClick>,
    /// Groups listing their arrivals.
    expanded_groups: HashSet<RepeatKey>,
    expand_states: HashMap<i64, f32>,
    /// Stored notifications' icons by cache id: how each is backed, or
    /// `None` when it could not be loaded. Drawn under `ui::icon_key`.
    icons: HashMap<String, Option<IconBacking>>,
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
            hovered_dnd: false,
            hovered_action: None,
            hovered_dismiss: false,
            hovered_group: Vec::new(),
            hovered_key: None,
            hovered_dismiss_all: false,
            hovered_show_less: false,
            hovered_arrival: None,
            hovered_body_click: None,
            expanded_groups: HashSet::new(),
            expand_states: HashMap::new(),
            icons: HashMap::new(),
        }
    }

    /// How far the panel is pushed right by the slide animation, in panel
    /// space. Fully closed moves the shadow off-screen along with the panel.
    fn slide_offset(&self) -> f32 {
        (1.0 - self.slide_t) * CENTER_WINDOW_W
    }

    /// Height of the scrolling body, between the header and the footer.
    fn body_h(&self) -> f32 {
        (footer_y(self.panel_h) - BODY_Y).max(0.0)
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
        dnd_on: bool,
    ) {
        let s = StyleResolver::new(theme);
        let x = self.slide_offset();
        let body_h = self.body_h();
        let inner_w = CENTER_W - BORDER * 2.0;

        list.push_transform();
        list.translate(CENTER_MARGIN, CENTER_MARGIN);

        // The panel owns scroll content whose logical bounds exceed the visible
        // viewport, so name the aggregate without declaring the viewport as a
        // hard allocation boundary.
        list.push_debug_scope("center.panel");
        let panel = GRect::new(x, 0.0, CENTER_W, self.panel_h);
        card::paint_surface(
            list,
            panel,
            surface(
                gradient(0x15191d, 0x0f1215),
                EdgeWidths::uniform(BORDER),
                0x030405,
            ),
            &panel_shadows(),
            |list| {
                // The sunken body, then the raised header over its top edge.
                let body = GRect::new(x + BORDER, BODY_Y, inner_w, body_h);
                card::paint_surface(
                    list,
                    body,
                    surface(
                        gradient(0x14171a, 0x101315),
                        EdgeWidths::uniform(0.0),
                        0x000000,
                    ),
                    &[shadow(0.0, 1.0, 3.0, rgba8([0, 0, 0], 0.5), true)],
                    |_| {},
                );
                let header = GRect::new(x + BORDER, BORDER, inner_w, HEADER_H);
                list.push_debug_scope_rect("center.header", header);
                card::paint_surface(
                    list,
                    header,
                    surface(
                        gradient(0x272d33, 0x181c20),
                        EdgeWidths::new(0.0, 0.0, 1.0, 0.0),
                        0x0a0b0d,
                    ),
                    &[shadow(0.0, 1.0, 0.0, rgba8([255, 255, 255], 0.11), true)],
                    |_| {},
                );
                list.pop_debug_scope();
            },
        );
        self.draw_header(list, theme, x, notifications.len());
        self.draw_footer(list, theme, x, dnd_on);

        if notifications.is_empty() {
            draw_empty_state(
                list,
                &s,
                GRect::new(
                    x + BORDER + EMPTY_PAD_X,
                    BODY_Y,
                    inner_w - EMPTY_PAD_X * 2.0,
                    body_h,
                ),
                if dnd_on {
                    PhosphorIcon::BellSlash
                } else {
                    PhosphorIcon::Tray
                },
                EMPTY_TITLE,
                if dnd_on { EMPTY_DND_HINT } else { EMPTY_HINT },
            );
        } else {
            self.content_height = self.calculate_content_height(notifications, list, theme);
            let max_scroll = (self.content_height - body_h).max(0.0);
            self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

            list.push_clip_viewport(GRect::new(x + BORDER, BODY_Y, inner_w, body_h));
            let now = Utc::now();
            let mut y = BODY_Y + BODY_PAD - self.scroll_offset;
            for group in repeats::group(notifications) {
                let notification = group.newest();
                let view = self.group_view(&group, now);
                let expand_t = self.expand_t(notification.id);
                let card_h = card::card_height(list, theme, &view, CARD_W, expand_t);
                let rect = GRect::new(x + CARD_X, y, CARD_W, card_h);
                let peeks = self.shows_peeks(&group);
                let item = GRect::new(
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height + if peeks { GROUP_PEEK } else { 0.0 },
                );
                list.push_debug_scope_rect(format!("center.card.{}", notification.id), item);
                if peeks {
                    draw_peeks(list, rect);
                }
                card::draw_card(
                    list,
                    theme,
                    &view,
                    CardPaint {
                        rect,
                        expand_t,
                        hovered: self.hovered_card_id == Some(notification.id),
                        controls: Some((self.cursor_pos.0 as f32, self.cursor_pos.1 as f32)),
                        behind: false,
                    },
                );
                list.pop_debug_scope();
                y += item.height + CARD_GAP;
            }
            list.pop_clip();

            if self.content_height > body_h {
                list.push_debug_scope("center.scrollbar");
                self.draw_scroll_bar(list, theme, x, BODY_Y, body_h);
                list.pop_debug_scope();
            }
        }
        list.pop_debug_scope();
        list.pop_transform();
    }

    /// Whether `group` is listing its arrivals.
    fn is_expanded(&self, group: &Group) -> bool {
        group.count() > 1
            && group
                .key()
                .is_some_and(|key| self.expanded_groups.contains(&key))
    }

    /// Whether a collapsed group's edges peek out below its card.
    fn shows_peeks(&self, group: &Group) -> bool {
        group.count() > 1 && !self.is_expanded(group)
    }

    /// The card for a group: its newest arrival, counting the rest, and
    /// listing them while expanded.
    fn group_view<'a>(&self, group: &Group<'a>, now: DateTime<Utc>) -> CardView<'a> {
        let notif = group.newest();
        let mut view = self.notification_view(notif);
        if group.count() < 2 {
            return view;
        }
        view.repeats = group.count();
        let age = format!(
            "{} · {}",
            repeats::since_note(group, now),
            format_time_ago(notif.created_at)
        );
        view.meta = card::meta_text(
            &notif.payload.source,
            view.via_server,
            &notif.server_label,
            notif.payload.exclusive,
            Some(&age),
        );
        if self.is_expanded(group) {
            view.arrivals = Some(ArrivalList {
                rows: group
                    .arrivals
                    .iter()
                    .take(repeats::LISTED_ARRIVALS)
                    .map(|n| ArrivalRow {
                        time: repeats::clock(n.created_at, now),
                        message: one_line(&n.payload.message),
                    })
                    .collect(),
                earlier: repeats::earlier_note(group, now),
            });
        }
        view
    }

    /// Height a group takes in the list: its card, plus the peeking edges
    /// while collapsed.
    fn item_height(
        &self,
        list: &mut DrawList,
        theme: &Theme,
        group: &Group,
        now: DateTime<Utc>,
    ) -> f32 {
        let view = self.group_view(group, now);
        let card_h =
            card::card_height(list, theme, &view, CARD_W, self.expand_t(group.newest().id));
        card_h
            + if self.shows_peeks(group) {
                GROUP_PEEK
            } else {
                0.0
            }
    }

    /// The card for one stored notification.
    fn notification_view<'a>(&self, notif: &'a StoredNotification) -> CardView<'a> {
        let via_server = card::via_server(&notif.server_key, &notif.server_label);
        let backing = self.icons.get(&notif.payload.icon_id).copied().flatten();
        CardView {
            kind: CardKind::Center,
            title: &notif.payload.title,
            message: &notif.payload.message,
            meta: card::meta_text(
                &notif.payload.source,
                via_server,
                &notif.server_label,
                notif.payload.exclusive,
                Some(&format_time_ago(notif.created_at)),
            ),
            via_server,
            severity: card::severity(&notif.payload.status),
            icon_key: backing.map(|_| crate::ui::icon_key(&notif.payload.icon_id)),
            icon_backing: backing.unwrap_or_default(),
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
            ongoing: notif.ongoing,
            repeats: 1,
            arrivals: None,
            resolved: None,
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
        let visible_h = self.frame.body_h();
        let max = (self.frame.content_height - visible_h).max(0.0);
        self.frame.scroll_offset = self.frame.scroll_offset.clamp(0.0, max);
    }

    /// Returns the clicked element, if any.
    pub fn on_click(&self) -> Option<CenterClick> {
        self.frame.click()
    }

    /// Show or hide a group's list of arrivals.
    pub fn toggle_group(&mut self, key: RepeatKey) {
        self.frame.toggle_group(key);
    }

    /// Make each stored notification's icon drawable: loaded from the cache
    /// into the shared atlas the first time any window shows it. Asked of
    /// the host every frame (a map lookup once loaded), since the app may
    /// have dropped an icon from the atlas while no notification used it.
    pub fn ensure_icons(&mut self, store: &SharedStore, host: &mut UiHost, cache: &IconCache) {
        let store = store.read().unwrap();
        for notif in store.list() {
            let icon_id = &notif.payload.icon_id;
            if icon_id.is_empty() {
                continue;
            }
            let backing = host.icon(cache, icon_id);
            match self.frame.icons.get_mut(icon_id) {
                Some(held) => *held = backing,
                None => {
                    self.frame.icons.insert(icon_id.clone(), backing);
                }
            }
        }
    }

    /// Forget icons and expand state of notifications no longer in the store.
    /// (The atlas itself is pruned by the app, which also knows the popup's.)
    pub fn prune_icons(&mut self, store: &SharedStore) {
        let store = store.read().unwrap();
        let ids: HashSet<i64> = store.list().iter().map(|n| n.id).collect();
        let icon_ids: HashSet<&str> = store
            .list()
            .iter()
            .map(|n| n.payload.icon_id.as_str())
            .collect();
        self.frame
            .icons
            .retain(|id, _| icon_ids.contains(id.as_str()));
        self.frame.expand_states.retain(|id, _| ids.contains(id));
    }

    /// Advance animations and build this frame's draw list. The caller presents
    /// `self.surface` via `ui::render_surface` afterwards.
    pub fn build(
        &mut self,
        list: &mut DrawList,
        theme: &Theme,
        store: &SharedStore,
        dnd_on: bool,
        dt: f32,
    ) {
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
        self.frame.prune_expanded(notifications);
        let (cx, cy) = self.frame.cursor_pos;
        self.frame.update_hover(
            notifications,
            list,
            theme,
            cx as f32 - slide_offset,
            cy as f32,
        );
        self.frame.update_expand(notifications, list, theme, dt);
        self.frame.build_frame(list, theme, notifications, dnd_on);
    }
}

impl CenterFrameState {
    /// What a click does where the pointer was last seen: one of the keys
    /// under it, or the card body's own click.
    fn click(&self) -> Option<CenterClick> {
        if self.hovered_dnd {
            return Some(CenterClick::ToggleDnd);
        }
        if self.hovered_close {
            return Some(CenterClick::Close);
        }
        if self.hovered_clear_all {
            return Some(CenterClick::ClearAll);
        }
        if let Some((id, idx)) = self.hovered_action {
            return Some(CenterClick::Action(id, idx));
        }
        if let Some(id) = self.hovered_arrival {
            return Some(CenterClick::Dismiss(vec![id]));
        }
        if self.hovered_show_less {
            return self.hovered_key.clone().map(CenterClick::ToggleGroup);
        }
        // The × key and Dismiss All take every arrival a card stands for.
        if self.hovered_dismiss || self.hovered_dismiss_all {
            return Some(CenterClick::Dismiss(self.hovered_group.clone()));
        }
        self.hovered_body_click.clone()
    }

    fn draw_header(&self, list: &mut DrawList, theme: &Theme, x_offset: f32, count: usize) {
        let s = StyleResolver::new(theme);
        // Content is centred above the header's 1 px bottom border.
        let content_h = HEADER_H - 1.0;
        let mut title = carve(
            s.sans_block("Notifications", 0.0, 0.0, TextSize::Menu, Ink::Title)
                .with_size(HEADER_TITLE_SIZE)
                .with_weight(Weight::MEDIUM),
        );
        let (title_w, title_h) = list.measure_block(&title);
        let title_x = x_offset + BORDER + HEADER_PAD_L;
        title.x = title_x;
        title.y = BORDER + (content_h - title_h) * 0.5;
        list.text(title);
        if count > 0 {
            let mut count_block =
                s.mono_block(count.to_string(), 0.0, 0.0, TextSize::Meta, Ink::Muted);
            let count_h = list.measure_block(&count_block).1;
            count_block.x = title_x + title_w + HEADER_GAP;
            count_block.y = BORDER + (content_h - count_h) * 0.5;
            list.text(count_block);
        }

        // Header actions are real gameui keys laid out by an HStack. Clear All
        // uses the button's intrinsic (fit-content) width.
        let (clear_rect, close_rect) = header_button_rects(list, theme, x_offset);
        let input = InputState {
            mouse_x: self.cursor_pos.0 as f32,
            mouse_y: self.cursor_pos.1 as f32,
            ..Default::default()
        };
        let mut focus = FocusState::new();
        if count > 0 {
            let overlay = card::key_overlay(CLEAR_KEY_H);
            let mut ctx = DrawContext::new(list, &mut focus, theme, &input, CENTER_W, HEADER_H)
                .with_style(&overlay);
            Button::new("Clear All").draw(clear_rect, &mut ctx);
        }
        let mut ctx = DrawContext::new(list, &mut focus, theme, &input, CENTER_W, HEADER_H);
        close_key().draw(close_rect, &mut ctx);
    }

    /// The footer: a top border over the panel's own gradient, the
    /// "Do not disturb" label, the held-popups note while it is on, and the
    /// switch at the right.
    fn draw_footer(&self, list: &mut DrawList, theme: &Theme, x_offset: f32, dnd_on: bool) {
        let s = StyleResolver::new(theme);
        let top = footer_y(self.panel_h);
        let inner_w = CENTER_W - BORDER * 2.0;
        let footer = GRect::new(x_offset + BORDER, top, inner_w, FOOTER_H);
        list.push_debug_scope_rect("center.footer", footer);
        list.quad(footer.x, top, inner_w, 1.0, hex(0x0a0c0d));
        list.quad(footer.x, top + 1.0, inner_w, 1.0, hex(0x262b2f));

        let content_y = top + 1.0;
        let content_h = FOOTER_H - 1.0;
        let mut label = s.sans_block(FOOTER_LABEL, 0.0, 0.0, TextSize::Row, Ink::Row);
        let (label_w, label_h) = list.measure_block(&label);
        label.x = footer.x + FOOTER_PAD_L;
        label.y = content_y + (content_h - label_h) * 0.5;
        list.text(label);

        let switch = dnd_switch_rect(theme, x_offset, self.panel_h);
        if dnd_on {
            let note_x = footer.x + FOOTER_PAD_L + label_w + FOOTER_GAP;
            let mut note = s
                .mono_block(FOOTER_DND_NOTE, 0.0, 0.0, TextSize::Meta, Ink::Muted)
                .with_size(FOOTER_NOTE_SIZE)
                .with_max_width((switch.x - FOOTER_GAP - note_x).max(1.0));
            let note_h = list.measure_block(&note).1;
            note.x = note_x;
            note.y = content_y + (content_h - note_h) * 0.5;
            list.text(note);
        }

        let input = InputState {
            mouse_x: self.cursor_pos.0 as f32,
            mouse_y: self.cursor_pos.1 as f32,
            ..Default::default()
        };
        let mut focus = FocusState::new();
        let mut ctx = DrawContext::new(list, &mut focus, theme, &input, CENTER_W, self.panel_h);
        Toggle::new().draw(dnd_on, switch, &mut ctx);
        list.pop_debug_scope();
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
        self.hovered_dnd = false;
        self.hovered_action = None;
        self.hovered_dismiss = false;
        self.hovered_group.clear();
        self.hovered_key = None;
        self.hovered_dismiss_all = false;
        self.hovered_show_less = false;
        self.hovered_arrival = None;
        self.hovered_body_click = None;

        if dnd_switch_rect(theme, 0.0, self.panel_h).contains(cx, cy) {
            self.hovered_dnd = true;
            return;
        }

        let (clear_rect, close_rect) = header_button_rects(list, theme, 0.0);
        if close_rect.contains(cx, cy) {
            self.hovered_close = true;
            return;
        }

        if !notifications.is_empty() && clear_rect.contains(cx, cy) {
            self.hovered_clear_all = true;
            return;
        }

        // Cards, which the header and footer cover at either end.
        if cy < BODY_Y || cy >= footer_y(self.panel_h) {
            return;
        }

        let now = Utc::now();
        let mut y = BODY_Y + BODY_PAD - self.scroll_offset;
        for group in repeats::group(notifications) {
            let notif = group.newest();
            let view = self.group_view(&group, now);
            let card_h = card::card_height(list, theme, &view, CARD_W, self.expand_t(notif.id));
            let rect = GRect::new(CARD_X, y, CARD_W, card_h);
            if rect.contains(cx, cy) {
                self.hover_card(list, theme, &group, &view, rect, cx, cy);
                return;
            }
            y += card_h
                + if self.shows_peeks(&group) {
                    GROUP_PEEK
                } else {
                    0.0
                }
                + CARD_GAP;
        }
    }

    /// Note what the pointer at (`cx`, `cy`) is over inside `group`'s card,
    /// drawn as `view` at `rect`.
    #[allow(clippy::too_many_arguments)]
    fn hover_card(
        &mut self,
        list: &mut DrawList,
        theme: &Theme,
        group: &Group,
        view: &CardView,
        rect: GRect,
        cx: f32,
        cy: f32,
    ) {
        let notif = group.newest();
        self.hovered_card_id = Some(notif.id);
        self.hovered_group = group.ids();
        self.hovered_key = group.key().filter(|_| group.count() > 1);
        if card::close_rect(theme, rect).contains(cx, cy) {
            self.hovered_dismiss = true;
            return;
        }
        if let Some(keys) = card::group_key_rects(list, theme, view, rect) {
            if keys.dismiss_all.contains(cx, cy) {
                self.hovered_dismiss_all = true;
                return;
            }
            if keys.show_less.contains(cx, cy) {
                self.hovered_show_less = true;
                return;
            }
        }
        let rows = card::arrival_row_rects(list, theme, view, rect);
        if let Some(i) = rows
            .iter()
            .position(|row| card::arrival_close_rect(theme, *row).contains(cx, cy))
        {
            self.hovered_arrival = Some(group.arrivals[i].id);
            return;
        }
        if !notif.timed_out {
            // A timed-out card's pill stands in for the actions; it isn't
            // one of them.
            self.hovered_action = card::action_rects(list, theme, view, rect)
                .iter()
                .position(|r| r.contains(cx, cy))
                .map(|i| (notif.id, i));
            if self.hovered_action.is_some() {
                return;
            }
        }
        self.hovered_body_click = if self.shows_peeks(group) {
            self.hovered_key.clone().map(CenterClick::ToggleGroup)
        } else if group.count() == 1 && view.body_click_dismisses() {
            Some(CenterClick::Dismiss(vec![notif.id]))
        } else {
            None
        };
    }

    /// Show or hide a group's list of arrivals.
    fn toggle_group(&mut self, key: RepeatKey) {
        if !self.expanded_groups.remove(&key) {
            self.expanded_groups.insert(key);
        }
    }

    /// Forget expanded groups that are gone or no longer repeat.
    fn prune_expanded(&mut self, notifications: &[StoredNotification]) {
        if self.expanded_groups.is_empty() {
            return;
        }
        let live: HashSet<RepeatKey> = repeats::group(notifications)
            .iter()
            .filter(|g| g.count() > 1)
            .filter_map(|g| g.key())
            .collect();
        self.expanded_groups.retain(|key| live.contains(key));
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

        let now = Utc::now();
        for group in repeats::group(notifications) {
            let notif = group.newest();
            let view = self.group_view(&group, now);
            let overflows = card::message_overflows(list, theme, &view, CARD_W);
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
        let now = Utc::now();
        let groups = repeats::group(notifications);
        let cards: f32 = groups
            .iter()
            .map(|group| self.item_height(list, theme, group, now))
            .sum();
        let gaps = CARD_GAP * groups.len().saturating_sub(1) as f32;
        BODY_PAD * 2.0 + cards + gaps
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
            // Inside the body's right padding.
            x_offset + CENTER_W - BORDER - SCROLL_BAR_W - 1.0,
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
    (surface_h as f32 / scale as f32 - CENTER_MARGIN * 2.0).max(BODY_Y + FOOTER_H + BORDER)
}

#[derive(Debug, Clone, PartialEq)]
pub enum CenterClick {
    Close,
    ClearAll,
    Action(i64, usize),
    /// Remove these arrivals: a card's × key or Dismiss All (every arrival
    /// it stands for), a listed arrival's ×, or a body click on a card with
    /// no actions.
    Dismiss(Vec<i64>),
    /// Show or hide a group's list of arrivals.
    ToggleGroup(RepeatKey),
    /// The footer's do-not-disturb switch.
    ToggleDnd,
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

    /// The area the panel at `rect` paints, its shadow included.
    fn panel_ink_rect(rect: GRect) -> GRect {
        panel_shadows()
            .iter()
            .fold(rect, |ink, shadow| ink.union(shadow.ink_rect(rect)))
    }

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

        let view = state.notification_view(&notifications[0]);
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
        let y = BODY_Y + BODY_PAD;
        let h = card::card_height(&mut list, &theme, &view, CARD_W, 0.0);
        let pill =
            card::action_rects(&mut list, &theme, &view, GRect::new(CARD_X, y, CARD_W, h))[0];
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
        assert!(state.notification_view(&notif).actions.is_empty());
    }

    fn validate(notifications: &[StoredNotification], scroll: f32) -> (DrawList, CenterFrameState) {
        let mut list = DrawList::with_font_system(shared_font_system());
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.scroll_offset = scroll;
        state.build_frame(&mut list, &crate::ui::theme(), notifications, false);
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
        assert!(
            report.node("\"No notifications\"").is_some(),
            "{}",
            report.to_text()
        );
        assert!(report.node("Button \"Clear All\"").is_none());
    }

    #[test]
    fn footer_shows_the_dnd_switch_and_its_note_only_while_on() {
        let (mut list, _) = validate(&[], 0.0);
        let report = DebugReport::measured(&mut list, window_rect());
        assert!(
            report.node("center.footer").is_some(),
            "{}",
            report.to_text()
        );
        assert!(report.node("\"Do not disturb\"").is_some());
        let text = report.to_text();
        assert!(!text.contains(FOOTER_DND_NOTE), "{text}");
        assert!(text.contains("Notifications that expire"), "{text}");

        let mut list = DrawList::with_font_system(shared_font_system());
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &crate::ui::theme(), &[], true);
        let report = DebugReport::measured(&mut list, window_rect());
        report.assert_clean();
        let text = report.to_text();
        assert!(text.contains(FOOTER_DND_NOTE), "{text}");
        assert!(text.contains("Popups are held"), "{text}");
    }

    #[test]
    fn hovering_the_dnd_switch_marks_it_and_nothing_else() {
        let notifications = [stored(1, "Message", &[])];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let theme = crate::ui::theme();
        let switch = dnd_switch_rect(&theme, 0.0, TEST_HEIGHT);
        assert_eq!(
            switch.bottom() + (FOOTER_H - 1.0 - switch.height) * 0.5,
            TEST_HEIGHT - BORDER
        );
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            switch.x + 2.0,
            switch.y + 2.0,
        );
        assert!(state.hovered_dnd);
        assert_eq!(state.hovered_card_id, None);
    }

    #[test]
    fn body_stops_at_the_footer() {
        let state = CenterFrameState::new(TEST_HEIGHT);
        assert_eq!(BODY_Y + state.body_h() + FOOTER_H + BORDER, TEST_HEIGHT);
    }

    #[test]
    fn hovering_a_cards_close_key_marks_it_for_dismissal() {
        let notifications = [stored(1, "Approve the deploy?", &["Approve"])];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let theme = crate::ui::theme();
        let view = state.notification_view(&notifications[0]);
        let h = card::card_height(&mut list, &theme, &view, CARD_W, 0.0);
        let rect = GRect::new(CARD_X, BODY_Y + BODY_PAD, CARD_W, h);
        let close = card::close_rect(&theme, rect);
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            close.x + 2.0,
            close.y + 2.0,
        );
        assert_eq!(state.hovered_card_id, Some(1));
        assert!(state.hovered_dismiss);
        assert_eq!(state.hovered_action, None);

        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            rect.x + 20.0,
            rect.y + 20.0,
        );
        assert!(!state.hovered_dismiss);
    }

    /// One arrival of the notification that keeps coming back, `minutes_ago`.
    fn repeat(id: i64, minutes_ago: i64, message: &str) -> StoredNotification {
        let mut notif = stored(id, message, &["Renew"]);
        notif.payload.title = "AWS credentials renewed".to_string();
        notif.created_at = Utc::now() - Duration::minutes(minutes_ago);
        notif
    }

    /// Draw the frame again after `state` changed, checking it is clean.
    fn rebuild(state: &mut CenterFrameState, notifications: &[StoredNotification]) -> DrawList {
        let mut list = DrawList::with_font_system(shared_font_system());
        state.build_frame(&mut list, &crate::ui::theme(), notifications, false);
        let lints = LintConfig {
            off_screen: false,
            ..LintConfig::default()
        };
        DebugReport::measured(&mut list, window_rect())
            .with_lints(&lints)
            .assert_clean();
        list
    }

    /// The first card in the list, as drawn: its view and its rect.
    fn first_card<'a>(
        state: &CenterFrameState,
        list: &mut DrawList,
        notifications: &'a [StoredNotification],
    ) -> (CardView<'a>, GRect) {
        let theme = crate::ui::theme();
        let group = repeats::group(notifications).remove(0);
        let view = state.group_view(&group, Utc::now());
        let h = card::card_height(list, &theme, &view, CARD_W, 0.0);
        (view, GRect::new(CARD_X, BODY_Y + BODY_PAD, CARD_W, h))
    }

    fn click_at(
        state: &mut CenterFrameState,
        list: &mut DrawList,
        notifications: &[StoredNotification],
        rect: GRect,
    ) -> Option<CenterClick> {
        let theme = crate::ui::theme();
        state.update_hover(notifications, list, &theme, rect.x + 2.0, rect.y + 2.0);
        state.click()
    }

    #[test]
    fn repeats_collapse_into_one_card_with_a_count() {
        let notifications = [
            repeat(1, 90, "Renewed for profile one"),
            stored(2, "Something else", &[]),
            repeat(3, 60, "Renewed for profile two"),
            repeat(4, 30, "Renewed for profile three"),
        ];
        let (mut list, state) = validate(&notifications, 0.0);
        let report = DebugReport::measured(&mut list, window_rect());
        let text = report.to_text();
        assert!(text.contains("×3"), "{text}");
        assert!(text.contains("3× since"), "{text}");
        assert!(text.contains("Renewed for profile three"), "{text}");
        assert!(!text.contains("Renewed for profile one"), "{text}");
        assert!(report.node("center.card.4").is_some(), "{text}");
        assert!(report.node("center.card.1").is_none(), "{text}");
        // The header still counts every arrival.
        assert!(report.node("\"4\"").is_some(), "{text}");

        // The group takes its peeking edges' room, below the newest card.
        let theme = crate::ui::theme();
        let now = Utc::now();
        let groups = repeats::group(&notifications);
        assert_eq!(groups.len(), 2);
        let heights: f32 = groups
            .iter()
            .map(|g| state.item_height(&mut list, &theme, g, now))
            .sum();
        assert_eq!(state.content_height, BODY_PAD * 2.0 + heights + CARD_GAP);
        let group_card = card::card_height(
            &mut list,
            &theme,
            &state.group_view(&groups[1], now),
            CARD_W,
            0.0,
        );
        assert_eq!(
            state.item_height(&mut list, &theme, &groups[1], now),
            group_card + GROUP_PEEK
        );
    }

    #[test]
    fn newest_card_comes_first() {
        let notifications = [repeat(1, 30, "Older"), stored(2, "Newer", &[])];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let (_, rect) = first_card(&state, &mut list, &notifications);
        let theme = crate::ui::theme();
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            rect.x + 20.0,
            rect.y + 20.0,
        );
        assert_eq!(state.hovered_card_id, Some(2));
    }

    #[test]
    fn a_groups_close_key_dismisses_every_arrival() {
        let notifications = [repeat(1, 90, "a"), repeat(2, 60, "b"), repeat(3, 30, "c")];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let (_, rect) = first_card(&state, &mut list, &notifications);
        let close = card::close_rect(&crate::ui::theme(), rect);
        assert_eq!(
            click_at(&mut state, &mut list, &notifications, close),
            Some(CenterClick::Dismiss(vec![3, 2, 1]))
        );
    }

    #[test]
    fn clicking_a_collapsed_group_lists_its_arrivals() {
        let notifications = [
            repeat(1, 90, "First renewal"),
            repeat(2, 60, "Second renewal"),
            repeat(3, 30, "Third renewal"),
        ];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let theme = crate::ui::theme();
        let key = repeats::group(&notifications)[0].key().unwrap();
        let (_, rect) = first_card(&state, &mut list, &notifications);
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            rect.x + 20.0,
            rect.y + 20.0,
        );
        assert_eq!(state.click(), Some(CenterClick::ToggleGroup(key.clone())));

        state.toggle_group(key.clone());
        let mut list = rebuild(&mut state, &notifications);
        let text = DebugReport::measured(&mut list, window_rect()).to_text();
        for expected in [
            "Dismiss All 3",
            card::SHOW_LESS,
            "First renewal",
            "Second renewal",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }

        let (view, rect) = first_card(&state, &mut list, &notifications);
        // An expanded group no longer peeks, and its body click does nothing.
        assert_eq!(
            state.item_height(
                &mut list,
                &theme,
                &repeats::group(&notifications)[0],
                Utc::now()
            ),
            rect.height
        );
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            rect.x + 20.0,
            rect.y + 20.0,
        );
        assert_eq!(state.click(), None);

        let rows = card::arrival_row_rects(&mut list, &theme, &view, rect);
        assert_eq!(rows.len(), 3);
        let row_close = card::arrival_close_rect(&theme, rows[1]);
        assert_eq!(
            click_at(&mut state, &mut list, &notifications, row_close),
            Some(CenterClick::Dismiss(vec![2]))
        );

        let keys = card::group_key_rects(&mut list, &theme, &view, rect).unwrap();
        assert_eq!(
            click_at(&mut state, &mut list, &notifications, keys.dismiss_all),
            Some(CenterClick::Dismiss(vec![3, 2, 1]))
        );
        assert_eq!(
            click_at(&mut state, &mut list, &notifications, keys.show_less),
            Some(CenterClick::ToggleGroup(key.clone()))
        );

        // Once the group stops repeating, it forgets it was open.
        state.prune_expanded(&notifications[2..]);
        assert!(state.expanded_groups.is_empty());
    }

    #[test]
    fn a_single_card_without_actions_goes_away_on_a_body_click() {
        let notifications = [stored(1, "FYI", &[])];
        let (mut list, mut state) = validate(&notifications, 0.0);
        let (_, rect) = first_card(&state, &mut list, &notifications);
        let theme = crate::ui::theme();
        state.update_hover(
            &notifications,
            &mut list,
            &theme,
            rect.x + 20.0,
            rect.y + 20.0,
        );
        assert_eq!(state.click(), Some(CenterClick::Dismiss(vec![1])));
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
        assert!(top.content_height > TEST_HEIGHT - BODY_Y);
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
        let mut ongoing = stored(
            1,
            "An ongoing, exclusive center card with action buttons.",
            &["Open", "Dismiss"],
        );
        ongoing.ongoing = true;
        ongoing.payload.exclusive = true;
        ongoing.errored_actions.insert(1);
        let notifications = [ongoing, timed_out, local];
        let mut list = gpu.draw_list();
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &crate::ui::theme(), &notifications, false);
        let report = DebugReport::measured(&mut list, window_rect());
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/center");
        report.write_to_dir(output).expect("write center report");
        let window = window_rect();
        let size = (window.width as u32, window.height as u32);
        let pixels = gpu.capture_on(&list, size, wgpu_gameui::Srgb::TRANSPARENT);
        write_png(output.join("frame.png"), &pixels, size).expect("write center screenshot");
        println!("wrote {}", output.join("frame.png").display());

        // A group of repeats, collapsed and then listing its arrivals.
        let repeats: Vec<_> = (0..7)
            .map(|i| {
                let mut notif = repeat(
                    10 + i,
                    (7 - i) * 30,
                    &format!("Credentials for profile dev-{i} renewed, valid for another hour."),
                );
                notif.payload.status = "info".to_string();
                notif
            })
            .chain([stored(20, "A card below the group.", &[])].map(|mut n| {
                n.created_at = Utc::now() - Duration::minutes(300);
                n
            }))
            .collect();
        for (name, expanded) in [("grouped", false), ("grouped-expanded", true)] {
            let mut list = gpu.draw_list();
            let mut state = CenterFrameState::new(TEST_HEIGHT);
            state.slide_t = 1.0;
            if expanded {
                state.toggle_group(repeats::group(&repeats)[0].key().unwrap());
            }
            state.build_frame(&mut list, &crate::ui::theme(), &repeats, false);
            DebugReport::measured(&mut list, window).assert_clean();
            let pixels = gpu.capture_on(&list, size, wgpu_gameui::Srgb::TRANSPARENT);
            let path = output.join(format!("{name}.png"));
            write_png(&path, &pixels, size).expect("write grouped screenshot");
            println!("wrote {}", path.display());
        }

        // The empty state.
        let mut list = gpu.draw_list();
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &crate::ui::theme(), &[], false);
        DebugReport::measured(&mut list, window).assert_clean();
        let pixels = gpu.capture_on(&list, size, wgpu_gameui::Srgb::TRANSPARENT);
        write_png(output.join("empty.png"), &pixels, size).expect("write empty screenshot");
        println!("wrote {}", output.join("empty.png").display());

        // The empty state with do not disturb on.
        let mut list = gpu.draw_list();
        let mut state = CenterFrameState::new(TEST_HEIGHT);
        state.slide_t = 1.0;
        state.build_frame(&mut list, &crate::ui::theme(), &[], true);
        DebugReport::measured(&mut list, window).assert_clean();
        let pixels = gpu.capture_on(&list, size, wgpu_gameui::Srgb::TRANSPARENT);
        write_png(output.join("empty-dnd.png"), &pixels, size).expect("write dnd screenshot");
        println!("wrote {}", output.join("empty-dnd.png").display());
    }

    #[test]
    fn panel_shadow_fits_inside_the_window_margin() {
        let panel = GRect::new(CENTER_MARGIN, CENTER_MARGIN, CENTER_W, TEST_HEIGHT);
        let ink = panel_ink_rect(panel);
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
        let ink = panel_ink_rect(GRect::new(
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
