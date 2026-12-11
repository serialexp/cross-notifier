// Notification card rendering (wgpu-gameui DrawList), in the Forge style.
//
// One card painter serves both the popup toasts and the notification center,
// following the cross-notifier redesign (`Main.dc.html` / `Center.dc.html` on
// the design canvas): a gradient sheet inside a hairline border, a 3 px status
// bar down the left edge, an optional 32 px icon, a carved title over a
// clamped body, a mono metadata line, an optional row of real gameui keys,
// and a ghost × that shows while the card is hovered. Layout and hit-testing
// share the same geometry functions so the two cannot drift.

use wgpu_gameui::color::{hex, oklch, rgba8};
use wgpu_gameui::layout::Rect;
use wgpu_gameui::{
    Background, Badge, BadgeTone, BoxShadow, Button, CornerRadii, DrawContext, DrawList,
    EdgeWidths, FocusState, GradientAxis, IconKey, Ink, InputState, LayerStack, PhosphorIcon,
    QuadStyle, Severity, StyleKey, StyleOverlay, StyleResolver, StyleValue, SurfacePainter,
    TextBlock, TextSize, Theme, Tone, Weight, WrapMode,
};

use crate::icon::IconBacking;
use crate::notification::{ActionState, Notification, Resolution};
use crate::server::{LOCAL_SERVER_KEY, LOCAL_SERVER_LABEL};

/// Width of a popup card.
pub const CARD_W: f32 = 300.0;
/// Transparent margin around the popup cards, so their drop shadow has room
/// inside the window.
pub const MARGIN: f32 = 16.0;
/// Popup window width: the card plus its margin on both sides.
pub const POPUP_W: f32 = CARD_W + MARGIN * 2.0;
pub const MAX_VISIBLE: usize = 4;
pub const STACK_PEEK: f32 = 20.0;
const STACK_SHRINK: f32 = 0.02; // each stacked card shrinks by 2%

/// The card's hairline border and corner radius.
const BORDER: f32 = 1.0;
const RADIUS: f32 = 1.0;
/// The status bar down the card's left edge.
const STATUS_BAR_W: f32 = 3.0;
/// A toast's resting height; hover-expanding a long body grows it.
const TOAST_MIN_H: f32 = 120.0;
/// Side of the icon slot.
pub const ICON_SIZE: f32 = 32.0;
/// Padding inside an icon plate: 4 px top and bottom, 3 px at the sides.
const PLATE_PAD_Y: f32 = 4.0;
const PLATE_PAD_X: f32 = 3.0;
/// Space between the icon and the text column.
const ICON_GAP: f32 = 10.0;
/// Space between the title, body, metadata and action rows.
const TEXT_GAP: f32 = 3.0;
/// Extra space above the action row, and between action keys.
const ACTION_MARGIN: f32 = 4.0;
const ACTION_GAP_X: f32 = 6.0;
/// Room kept clear right of the title for the × key.
const TITLE_PAD_R: f32 = 20.0;
/// Space between the title and the "ongoing" badge.
const BADGE_GAP: f32 = 6.0;
/// Extra space above an expanded toast's metadata (the design's hovered card).
const EXPANDED_META_GAP: f32 = 2.0;
/// Line heights, as multiples of the text size.
const TITLE_LEADING: f32 = 1.3;
const BODY_LEADING: f32 = 1.45;
const META_LEADING: f32 = 1.3;
/// The metadata line's mono size.
const META_SIZE: f32 = 9.5;
/// Body lines shown while a card is collapsed; a longer body ends the last
/// one in an ellipsis.
const COLLAPSED_LINES: u32 = 2;
/// Space between the server icon and the metadata text.
const META_ICON_GAP: f32 = 4.0;
/// The ghost × key: its face size and its inset from the card's corner.
const CLOSE_SIZE: f32 = 18.0;
const CLOSE_INSET: f32 = 5.0;
/// Action keys: 11 px labels, 10 px side padding, a 19 px face plus 2 px
/// travel (the design's `pad="2px 10px"` key).
pub const KEY_FONT: f32 = 11.0;
pub const KEY_PAD_X: f32 = 10.0;
const ACTION_KEY_H: f32 = 21.0;
/// A running action's key is at least this wide while it shows busy dots.
const LOADING_KEY_MIN_W: f32 = 60.0;
/// The repeat chip ("×7") after a repeated notification's title: a sunken
/// mono label with 2 px / 5 px / 3 px padding.
const CHIP_SIZE: f32 = 9.5;
const CHIP_PAD_X: f32 = 5.0;
const CHIP_PAD_T: f32 = 2.0;
const CHIP_PAD_B: f32 = 3.0;
/// An expanded group's arrivals: a sunken well 5 px under the metadata, of
/// 22 px rows with the time in a 34 px column 8 px from the message, and
/// room on the right for a row's × key, 3 px in.
const LIST_MARGIN: f32 = 5.0;
const LIST_BORDER: f32 = 1.0;
const ROW_H: f32 = 22.0;
const ROW_PAD_L: f32 = 8.0;
const ROW_PAD_R: f32 = 24.0;
const ROW_GAP: f32 = 8.0;
const ROW_TIME_W: f32 = 34.0;
const ROW_SIZE: f32 = 10.5;
const ROW_CLOSE_INSET_R: f32 = 3.0;
const ROW_CLOSE_INSET_T: f32 = 2.0;
/// The expanded group's Show less key: a ghost key with 8 px side padding.
const SHOW_LESS_PAD_X: f32 = 8.0;
pub const SHOW_LESS: &str = "Show less";

/// The popup's drop shadow. The design's sheet shadow (40px blur, 16px drop)
/// needs ~76px of empty window around every card; this keeps its colour but
/// tightens it to fit inside [`MARGIN`].
const SHADOW_BLUR: f32 = 8.0;
const SHADOW_Y: f32 = 3.0;

/// The stack labels ("2 ongoing notifications", "6 notifications total"):
/// plain text with 6 px of padding, 8 px from the cards.
const LABEL_PAD: f32 = 6.0;
const LABEL_LINE_H: f32 = 14.0;
const LABEL_GAP: f32 = 8.0;
/// Height of one stack label, padding included.
const LABEL_H: f32 = LABEL_PAD * 2.0 + LABEL_LINE_H;

/// The design's `--ok` green: the success status bar and the "Resolved by"
/// line.
fn success() -> [f32; 4] {
    oklch(0.7, 0.14, 145.0, 1.0)
}

/// Map a notification's `status` string onto Forge's severity tones.
pub fn severity(status: &str) -> Severity {
    match status {
        "success" => Severity::Success,
        "warning" => Severity::Warning,
        "error" => Severity::Error,
        _ => Severity::Info,
    }
}

/// The status bar colour for a severity (the design's `--notify-info`, `--ok`,
/// `--warn-rule` and `--danger-rule`).
pub fn status_color(theme: &Theme, severity: Severity) -> [f32; 4] {
    match severity {
        Severity::Info => theme.info,
        Severity::Success => success(),
        Severity::Warning => oklch(0.78, 0.14, 75.0, 1.0),
        Severity::Error => oklch(0.62, 0.18, 25.0, 1.0),
    }
}

/// Where a card is shown; the two differ in padding, height, fill and shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardKind {
    /// A popup toast: at least 120 px tall, metadata pinned to the bottom.
    Toast,
    /// A card in the notification center: as tall as its content.
    Center,
}

impl CardKind {
    /// Padding inside the border: top, right, bottom, left (the left side
    /// also clears the status bar).
    fn padding(self) -> [f32; 4] {
        match self {
            CardKind::Toast => [12.0, 12.0, 12.0, 15.0],
            CardKind::Center => [10.0, 10.0, 10.0, 13.0],
        }
    }

    fn min_height(self) -> f32 {
        match self {
            CardKind::Toast => TOAST_MIN_H,
            CardKind::Center => 0.0,
        }
    }

    /// Whether the metadata and actions sit at the bottom of a card taller
    /// than its content.
    fn pins_meta(self) -> bool {
        self == CardKind::Toast
    }

    /// The card's vertical gradient, lighter while hovered.
    fn fill(self, hovered: bool) -> Background {
        let (top, bottom) = match (self, hovered) {
            (CardKind::Toast, false) => (0x15191d, 0x0f1215),
            (CardKind::Toast, true) => (0x1b2025, 0x13171a),
            (CardKind::Center, false) => (0x171b1f, 0x111417),
            (CardKind::Center, true) => (0x1d2227, 0x15191c),
        };
        Background::LinearGradient {
            start: hex(top),
            end: hex(bottom),
            axis: GradientAxis::Vertical,
        }
    }
}

/// One action button on a card.
#[derive(Debug, Clone)]
pub struct CardAction<'a> {
    pub label: &'a str,
    /// The action's tracked state; `None` means idle.
    pub state: Option<ActionState>,
}

/// One listed arrival of a repeated notification.
#[derive(Debug, Clone)]
pub struct ArrivalRow {
    pub time: String,
    pub message: String,
}

/// An expanded group's arrivals, newest first, listed under its metadata.
#[derive(Debug, Clone, Default)]
pub struct ArrivalList {
    pub rows: Vec<ArrivalRow>,
    /// The line summing up older arrivals: "+ 2 earlier, from 09:12".
    pub earlier: Option<String>,
}

impl ArrivalList {
    fn lines(&self) -> usize {
        self.rows.len() + usize::from(self.earlier.is_some())
    }
}

/// Everything a card shows, independent of where it comes from (a live popup
/// [`Notification`] or a stored center entry).
#[derive(Debug, Clone)]
pub struct CardView<'a> {
    pub kind: CardKind,
    pub title: &'a str,
    pub message: &'a str,
    /// Muted metadata line under the body (sender, server, time); see
    /// [`meta_text`].
    pub meta: String,
    /// The notification arrived through a remote server: the metadata line
    /// leads with a server icon.
    pub via_server: bool,
    pub severity: Severity,
    /// Atlas key of the card's icon (registered in `UiHost`), if any.
    pub icon_key: Option<String>,
    /// Whether the icon sits on a light plate (see [`crate::icon::backing`]).
    pub icon_backing: IconBacking,
    pub actions: Vec<CardAction<'a>>,
    /// An ongoing notification: the title carries an "ongoing" badge.
    pub ongoing: bool,
    /// How many times the notification arrived; more than once puts a ×N
    /// chip after the title.
    pub repeats: usize,
    /// An expanded group: its arrivals listed under the metadata, and
    /// Dismiss All / Show less keys after the actions.
    pub arrivals: Option<ArrivalList>,
    /// Another client resolved the notification: this line ("✓ Resolved by
    /// laptop · Approve") takes the place of the action keys, and the card
    /// has no × key.
    pub resolved: Option<String>,
}

impl<'a> CardView<'a> {
    /// The card for a popup notification.
    pub fn popup(notification: &'a Notification) -> Self {
        let via_server = via_server(&notification.server_key, &notification.server_label);
        let meta = meta_text(
            notification.source(),
            via_server,
            &notification.server_label,
            notification.payload.exclusive,
            None,
        );
        let resolved = notification.resolved.as_ref().map(resolved_text);
        let actions: Vec<_> = if resolved.is_some() {
            Vec::new()
        } else {
            notification
                .payload
                .actions
                .iter()
                .enumerate()
                .map(|(i, action)| CardAction {
                    label: &action.label,
                    state: notification.action_states.get(i).copied(),
                })
                .collect()
        };
        Self {
            kind: CardKind::Toast,
            title: notification.title(),
            message: notification.message(),
            meta,
            via_server,
            // A resolved notification's status bar turns to success.
            severity: if resolved.is_some() {
                Severity::Success
            } else {
                severity(notification.status())
            },
            icon_key: notification
                .icon
                .is_some()
                .then(|| format!("popup-{}", notification.id)),
            icon_backing: notification.icon_backing,
            actions,
            ongoing: false,
            repeats: notification.repeat_count(),
            arrivals: None,
            resolved,
        }
    }

    /// Whether the card shows a × key while hovered. A resolved card is
    /// already on its way out, so it has none.
    pub fn closable(&self) -> bool {
        self.resolved.is_none()
    }

    /// Caption of an expanded group's key that removes every arrival.
    pub fn dismiss_all_label(&self) -> String {
        format!("Dismiss All {}", self.repeats)
    }

    /// Whether a click on the card body dismisses it. Cards with actions only
    /// dismiss through their × key, so a missed click on a key never throws
    /// the notification away.
    pub fn body_click_dismisses(&self) -> bool {
        self.actions
            .iter()
            .all(|action| action.state == Some(ActionState::Disabled))
    }
}

/// The line a resolved card shows: who resolved it, and with which action.
/// A client that sent no name reads "another client".
pub fn resolved_text(resolution: &Resolution) -> String {
    let by = if resolution.by.trim().is_empty() {
        "another client"
    } else {
        resolution.by.as_str()
    };
    if resolution.action.is_empty() {
        format!("\u{2713} Resolved by {by}")
    } else {
        format!("\u{2713} Resolved by {by} \u{b7} {}", resolution.action)
    }
}

/// Whether a notification arrived through a remote server rather than this
/// machine's own `/notify`. Records stored before origins were tracked have no
/// `server_key`; their label still tells the two apart.
pub fn via_server(server_key: &str, server_label: &str) -> bool {
    if server_key.is_empty() {
        !server_label.is_empty() && server_label != LOCAL_SERVER_LABEL
    } else {
        server_key != LOCAL_SERVER_KEY
    }
}

/// The card's metadata line: the sender, then the server it came through (if
/// any), then "exclusive" for a notification only one client may act on,
/// then the age when given. A local notification with no sender reads
/// "local" so the line is never blank.
pub fn meta_text(
    source: &str,
    via_server: bool,
    server_label: &str,
    exclusive: bool,
    age: Option<&str>,
) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if !source.is_empty() {
        parts.push(source);
    }
    if via_server {
        parts.push(server_label);
    }
    if parts.is_empty() {
        parts.push(LOCAL_SERVER_LABEL);
    }
    if exclusive {
        parts.push("exclusive");
    }
    if let Some(age) = age {
        parts.push(age);
    }
    parts.join(" · ")
}

/// How to paint one card.
#[derive(Debug, Clone, Copy)]
pub struct CardPaint {
    /// The card's border box.
    pub rect: Rect,
    /// Body reveal: 0.0 = collapsed to two lines, 1.0 = every line.
    pub expand_t: f32,
    /// The pointer is over the card: a lighter fill, and the × key shows.
    pub hovered: bool,
    /// Cursor position for the action keys and × key, or `None` to leave
    /// those out (stacked popup cards behind the front one).
    pub controls: Option<(f32, f32)>,
    /// A toast stacked behind the front one, which casts a smaller shadow.
    pub behind: bool,
}

/// Card geometry derived from its content and width.
struct Layout {
    kind: CardKind,
    /// Left edge of the content box (where the icon goes).
    content_x: f32,
    text_x: f32,
    text_w: f32,
    /// Width the title text may take (the badge and × room come off it).
    title_w: f32,
    title_h: f32,
    body_line_h: f32,
    body_full_h: f32,
    body_lines: f32,
    meta_h: f32,
    /// Width taken by the server icon (and its gap) before the metadata text.
    meta_icon_w: f32,
    /// Height of the action row (0 without actions or group keys).
    action_h: f32,
    /// Height of the "Resolved by" line (0 on a card nobody resolved).
    resolved_h: f32,
    /// Height of an expanded group's list of arrivals (0 without one).
    list_h: f32,
    /// Width of the list's time column: the design's 34 px, or the widest
    /// time when one names an earlier day.
    time_w: f32,
    has_body: bool,
    has_icon: bool,
}

impl Layout {
    fn new(list: &mut DrawList, s: &StyleResolver, view: &CardView, x: f32, w: f32) -> Self {
        let kind = view.kind;
        let [_, pad_r, _, pad_l] = kind.padding();
        let content_x = x + BORDER + pad_l;
        let has_icon = view.icon_key.is_some();
        let icon_space = if has_icon { ICON_SIZE + ICON_GAP } else { 0.0 };
        let text_x = content_x + icon_space;
        let text_w = (x + w - BORDER - pad_r - text_x).max(1.0);

        let badge_w = if view.ongoing {
            BADGE_GAP + Badge::new(BadgeTone::Draft).width(list, s, ONGOING_BADGE)
        } else {
            0.0
        };
        let chip = (view.repeats > 1).then(|| chip_size(list, s, view.repeats));
        let chip_w = chip.map_or(0.0, |(w, _)| BADGE_GAP + w);
        let title_w = (text_w - TITLE_PAD_R - badge_w - chip_w).max(1.0);
        let title_text_h = list
            .measure_block(&title_block(s, view.title, 0.0, 0.0, title_w))
            .1;
        let mut title_h = title_text_h;
        if view.ongoing {
            title_h = title_h.max(Badge::new(BadgeTone::Draft).height());
        }
        if let Some((_, h)) = chip {
            title_h = title_h.max(h);
        }
        let has_body = !view.message.trim().is_empty();
        let body_line_h = s.text_size(TextSize::Row) * BODY_LEADING;
        let body_full_h = if has_body {
            list.measure_block(&body_block(s, view.message, 0.0, 0.0, text_w))
                .1
        } else {
            0.0
        };
        let body_lines = (body_full_h / body_line_h).round().max(1.0);
        let meta_icon_w = if view.via_server {
            META_SIZE + META_ICON_GAP
        } else {
            0.0
        };
        let meta_h = list
            .measure_block(&meta_block(
                s,
                &view.meta,
                0.0,
                0.0,
                (text_w - meta_icon_w).max(1.0),
            ))
            .1;
        let action_h = if view.actions.is_empty() && view.arrivals.is_none() {
            0.0
        } else {
            ACTION_KEY_H
        };
        let resolved_h = match &view.resolved {
            Some(text) => {
                list.measure_block(&resolved_block(s, text, 0.0, 0.0, text_w))
                    .1
            }
            None => 0.0,
        };
        let (list_h, time_w) = match &view.arrivals {
            Some(arrivals) => (
                LIST_BORDER * 2.0 + ROW_H * arrivals.lines() as f32,
                arrivals.rows.iter().fold(ROW_TIME_W, |w, row| {
                    w.max(
                        list.measure_block(&row_time_block(s, &row.time, 0.0, 0.0))
                            .0,
                    )
                }),
            ),
            None => (0.0, 0.0),
        };
        Self {
            kind,
            content_x,
            text_x,
            text_w,
            title_w,
            title_h,
            body_line_h,
            body_full_h,
            body_lines,
            meta_h,
            meta_icon_w,
            action_h,
            resolved_h,
            list_h,
            time_w,
            has_body,
            has_icon,
        }
    }

    /// Where an expanded group's list of arrivals sits on a card drawn at
    /// `rect`: above the action row, like the keys measured from the bottom.
    fn list_rect(&self, rect: Rect) -> Option<Rect> {
        (self.list_h > 0.0).then(|| {
            let [_, _, pad_b, _] = self.kind.padding();
            let actions_top = rect.bottom() - BORDER - pad_b - self.action_h;
            let y = actions_top - TEXT_GAP - ACTION_MARGIN - self.list_h;
            Rect::new(self.text_x, y, self.text_w, self.list_h)
        })
    }

    fn overflows(&self) -> bool {
        self.has_body && self.body_lines > COLLAPSED_LINES as f32
    }

    /// Visible body height at reveal `expand_t`.
    fn body_h(&self, expand_t: f32) -> f32 {
        if !self.has_body {
            return 0.0;
        }
        let collapsed = self.body_lines.min(COLLAPSED_LINES as f32);
        let lines = collapsed + (self.body_lines - collapsed) * expand_t.clamp(0.0, 1.0);
        (lines * self.body_line_h).min(self.body_full_h)
    }

    /// Space above the metadata line.
    fn meta_gap(&self, expand_t: f32) -> f32 {
        match self.kind {
            CardKind::Toast => TEXT_GAP + EXPANDED_META_GAP * expand_t.clamp(0.0, 1.0),
            CardKind::Center => TEXT_GAP,
        }
    }

    /// Height of the metadata line plus the list of arrivals and the
    /// action row under it.
    fn footer_h(&self) -> f32 {
        let arrivals = if self.list_h > 0.0 {
            TEXT_GAP + LIST_MARGIN + self.list_h
        } else {
            0.0
        };
        let actions = if self.action_h > 0.0 {
            TEXT_GAP + ACTION_MARGIN + self.action_h
        } else {
            0.0
        };
        let resolved = if self.resolved_h > 0.0 {
            TEXT_GAP + ACTION_MARGIN + self.resolved_h
        } else {
            0.0
        };
        self.meta_h + arrivals + actions + resolved
    }

    /// Height of the title, body and footer rows.
    fn text_h(&self, expand_t: f32) -> f32 {
        let body = if self.has_body {
            TEXT_GAP + self.body_h(expand_t)
        } else {
            0.0
        };
        self.title_h + body + self.meta_gap(expand_t) + self.footer_h()
    }

    /// Height of the content box: the text column or the icon, whichever is
    /// taller.
    fn content_h(&self, expand_t: f32) -> f32 {
        let icon_h = if self.has_icon { ICON_SIZE } else { 0.0 };
        self.text_h(expand_t).max(icon_h)
    }

    /// The card's full height.
    fn card_h(&self, expand_t: f32) -> f32 {
        let [pad_t, _, pad_b, _] = self.kind.padding();
        (BORDER * 2.0 + pad_t + pad_b + self.content_h(expand_t)).max(self.kind.min_height())
    }
}

/// Text of the badge an ongoing notification's title carries.
const ONGOING_BADGE: &str = "ongoing";

/// The design's carved text: a hard black edge one pixel above the glyphs.
fn carve(block: TextBlock) -> TextBlock {
    block.with_shadow(0, 0, 0, 128, 0.0, -1.0, 0.0)
}

fn title_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    let size = s.text_size(TextSize::Menu);
    carve(
        s.sans_block(text, x, y, TextSize::Menu, Ink::Title)
            .with_weight(Weight::MEDIUM)
            .with_line_height(size * TITLE_LEADING)
            .with_max_width(w)
            .with_ellipsis(),
    )
}

fn body_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    let size = s.text_size(TextSize::Row);
    s.sans_block(text, x, y, TextSize::Row, Ink::Row)
        .with_line_height(size * BODY_LEADING)
        .with_max_width(w)
        .with_wrap(WrapMode::WordOrGlyph)
}

fn meta_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    s.mono_block(text, x, y, TextSize::Meta, Ink::Muted)
        .with_size(META_SIZE)
        .with_line_height(META_SIZE * META_LEADING)
        .with_max_width(w)
        .with_ellipsis()
}

/// The "Resolved by" line: the metadata's mono size, in the success green.
fn resolved_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    s.mono_block(text, x, y, TextSize::Meta, Ink::Muted)
        .with_size(META_SIZE)
        .with_line_height(META_SIZE * META_LEADING)
        .with_color_f32(success())
        .with_max_width(w)
        .with_ellipsis()
}

fn close_key() -> IconKey {
    IconKey::new(PhosphorIcon::X, CLOSE_SIZE).tone(Tone::Ghost)
}

fn chip_block(s: &StyleResolver, text: &str, x: f32, y: f32) -> TextBlock {
    s.mono_block(text, x, y, TextSize::Meta, Ink::Title)
        .with_size(CHIP_SIZE)
        .with_weight(Weight::MEDIUM)
        .with_line_height(CHIP_SIZE)
}

fn chip_text(repeats: usize) -> String {
    format!("×{repeats}")
}

/// Outer size of the repeat chip.
fn chip_size(list: &mut DrawList, s: &StyleResolver, repeats: usize) -> (f32, f32) {
    let w = list
        .measure_block(&chip_block(s, &chip_text(repeats), 0.0, 0.0))
        .0;
    (w + CHIP_PAD_X * 2.0, CHIP_SIZE + CHIP_PAD_T + CHIP_PAD_B)
}

fn row_time_block(s: &StyleResolver, text: &str, x: f32, y: f32) -> TextBlock {
    s.mono_block(text, x, y, TextSize::Meta, Ink::Muted)
        .with_size(META_SIZE)
        .with_line_height(META_SIZE * META_LEADING)
}

fn row_text_block(s: &StyleResolver, text: &str, ink: Ink, x: f32, y: f32, w: f32) -> TextBlock {
    s.sans_block(text, x, y, TextSize::Dense, ink)
        .with_size(ROW_SIZE)
        .with_line_height(ROW_SIZE * TITLE_LEADING)
        .with_max_width(w)
        .with_ellipsis()
}

/// The style the Show less key is drawn under: the small key with 8 px
/// side padding.
fn show_less_overlay() -> StyleOverlay {
    let mut overlay = key_overlay(ACTION_KEY_H);
    overlay.set(StyleKey::KeyPadX, StyleValue::Scalar(SHOW_LESS_PAD_X));
    overlay
}

fn show_less_key() -> Button {
    Button::new(SHOW_LESS).tone(Tone::Ghost)
}

/// Rect of row `index` in the list of arrivals whose well is `well`.
fn row_rect(well: Rect, index: usize) -> Rect {
    Rect::new(
        well.x + LIST_BORDER,
        well.y + LIST_BORDER + ROW_H * index as f32,
        well.width - LIST_BORDER * 2.0,
        ROW_H,
    )
}

/// The style keys on cards and the center header are drawn under: the
/// design's small key (`height` includes the 2 px travel), and a darker red
/// face for a failed action.
pub(crate) fn key_overlay(height: f32) -> StyleOverlay {
    let mut overlay = StyleOverlay::new();
    overlay
        .set(StyleKey::FontSize, StyleValue::Scalar(KEY_FONT))
        .set(StyleKey::KeyPadX, StyleValue::Scalar(KEY_PAD_X))
        .set(StyleKey::ButtonHeight, StyleValue::Scalar(height));
    for (key, l, c) in [
        (StyleKey::DangerFaceTop, 0.42, 0.09),
        (StyleKey::DangerFaceBottom, 0.34, 0.08),
        (StyleKey::DangerFaceTopHover, 0.46, 0.1),
        (StyleKey::DangerFaceBottomHover, 0.38, 0.09),
        (StyleKey::DangerFaceTopPressed, 0.38, 0.08),
        (StyleKey::DangerFaceBottomPressed, 0.31, 0.07),
    ] {
        overlay.set(key, StyleValue::Color(oklch(l, c, 25.0, 1.0)));
    }
    overlay.set(StyleKey::OnDanger, StyleValue::Color(hex(0xfdeaea)));
    overlay
}

/// The busy dots on a running action's key, in the muted ink rather than the
/// accent.
fn busy_overlay(theme: &Theme) -> StyleOverlay {
    let mut overlay = StyleOverlay::new();
    let muted = StyleResolver::new(theme).ink(Ink::Muted);
    overlay.set(StyleKey::Accent, StyleValue::Color(muted));
    overlay
}

fn is_running(view: &CardView) -> bool {
    view.actions
        .iter()
        .any(|action| action.state == Some(ActionState::Loading))
}

fn action_button(action: &CardAction, running: bool) -> Button {
    let button = Button::new(action.label);
    match action.state {
        // The running key stays down and shows busy dots instead of its label.
        Some(ActionState::Loading) => Button::new("").held(true),
        Some(ActionState::Disabled) => button.enabled(false),
        // While one action runs, the others wait.
        _ if running => button.enabled(false),
        // A failed action stays clickable (a retry), in the danger tone.
        Some(ActionState::Error) => button.tone(Tone::Danger),
        _ => button,
    }
}

/// The card's surface: the gradient fill inside the hairline border.
fn card_surface(kind: CardKind, hovered: bool) -> QuadStyle {
    QuadStyle {
        background: kind.fill(hovered),
        border_widths: EdgeWidths::uniform(BORDER),
        border_color: hex(0x030405),
        corner_radii: CornerRadii::uniform(RADIUS),
    }
}

fn black(alpha: f32) -> [f32; 4] {
    rgba8([0, 0, 0], alpha)
}

fn white(alpha: f32) -> [f32; 4] {
    rgba8([255, 255, 255], alpha)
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

/// The popup drop shadow (see [`SHADOW_BLUR`]).
pub fn popup_shadow() -> BoxShadow {
    shadow(0.0, SHADOW_Y, SHADOW_BLUR, black(0.7), false)
}

/// The shadows a card casts. A front toast wears the sheet shadow (outer
/// drops, a top highlight and a bottom shade); a toast stacked behind it a
/// single soft drop (the design's `0 4px 12px`, tightened like
/// [`popup_shadow`]); a center card the design's small drop.
fn card_shadows(kind: CardKind, behind: bool) -> Vec<BoxShadow> {
    match (kind, behind) {
        (CardKind::Toast, false) => vec![
            popup_shadow(),
            shadow(0.0, 2.0, 6.0, black(0.5), false),
            // The sheet's .12 highlight under the toast's own .06.
            shadow(0.0, 1.0, 0.0, white(0.17), true),
            shadow(0.0, -1.0, 0.0, black(0.5), true),
        ],
        (CardKind::Toast, true) => vec![
            shadow(0.0, SHADOW_Y, SHADOW_BLUR, black(0.5), false),
            shadow(0.0, 1.0, 0.0, white(0.05), true),
        ],
        (CardKind::Center, _) => vec![
            shadow(0.0, 2.0, 6.0, black(0.55), false),
            shadow(0.0, 1.0, 0.0, white(0.06), true),
        ],
    }
}

/// The area a card at `rect` paints, its shadows included.
fn card_ink_rect(kind: CardKind, behind: bool, rect: Rect) -> Rect {
    card_shadows(kind, behind)
        .iter()
        .fold(rect, |ink, shadow| ink.union(shadow.ink_rect(rect)))
}

/// Paint a surface with its shadows, recording `content` between the
/// background and the border.
pub(crate) fn paint_surface(
    list: &mut DrawList,
    rect: Rect,
    surface: QuadStyle,
    shadows: &[BoxShadow],
    content: impl FnOnce(&mut DrawList),
) {
    let padding_box = Rect::new(
        rect.x + surface.border_widths.left,
        rect.y + surface.border_widths.top,
        (rect.width - surface.border_widths.left - surface.border_widths.right).max(0.0),
        (rect.height - surface.border_widths.top - surface.border_widths.bottom).max(0.0),
    );
    let radii = surface.corner_radii;
    let mut painter = SurfacePainter::new(list, rect, padding_box, radii, surface, shadows, &[]);
    painter.paint_pre_content();
    content(painter.draw_list());
    painter.paint_post_content();
}

/// Full card height for `view` at width `w` and reveal `expand_t`.
pub fn card_height(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    w: f32,
    expand_t: f32,
) -> f32 {
    let s = StyleResolver::new(theme);
    Layout::new(list, &s, view, 0.0, w).card_h(expand_t)
}

/// Whether the body is longer than the collapsed two lines (so hovering the
/// card should expand it).
pub fn message_overflows(list: &mut DrawList, theme: &Theme, view: &CardView, w: f32) -> bool {
    let s = StyleResolver::new(theme);
    Layout::new(list, &s, view, 0.0, w).overflows()
}

/// Rects of the card's action keys, in action order, for a card drawn at
/// `rect`: a row along the bottom of the text column. Shared by drawing and
/// click handling.
pub fn action_rects(list: &mut DrawList, theme: &Theme, view: &CardView, rect: Rect) -> Vec<Rect> {
    let overlay = key_overlay(ACTION_KEY_H);
    let s = StyleResolver::with_overlay(theme, &overlay);
    let layout = Layout::new(list, &s, view, rect.x, rect.width);
    let [_, _, pad_b, _] = view.kind.padding();
    let y = rect.bottom() - BORDER - pad_b - ACTION_KEY_H;
    let mut x = layout.text_x;
    view.actions
        .iter()
        .map(|action| {
            let label_w = Button::new(action.label).intrinsic_size(list, &s).0;
            let w = if action.state == Some(ActionState::Loading) {
                label_w.max(LOADING_KEY_MIN_W)
            } else {
                label_w
            };
            let r = Rect::new(x, y, w, ACTION_KEY_H);
            x += w + ACTION_GAP_X;
            r
        })
        .collect()
}

/// The keys an expanded group adds to its action row, for a card drawn at
/// `rect`.
#[derive(Debug, Clone, Copy)]
pub struct GroupKeys {
    /// "Dismiss All 7", after the notification's own actions.
    pub dismiss_all: Rect,
    /// The ghost "Show less" key, at the row's right end.
    pub show_less: Rect,
}

/// Rects of an expanded group's keys, or `None` for a card that lists no
/// arrivals. Shared by drawing and click handling.
pub fn group_key_rects(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    rect: Rect,
) -> Option<GroupKeys> {
    view.arrivals.as_ref()?;
    let overlay = key_overlay(ACTION_KEY_H);
    let s = StyleResolver::with_overlay(theme, &overlay);
    let layout = Layout::new(list, &s, view, rect.x, rect.width);
    let [_, _, pad_b, _] = view.kind.padding();
    let y = rect.bottom() - BORDER - pad_b - ACTION_KEY_H;
    let x = action_rects(list, theme, view, rect)
        .last()
        .map_or(layout.text_x, |r| r.right() + ACTION_GAP_X);
    let dismiss_w = Button::new(view.dismiss_all_label())
        .intrinsic_size(list, &s)
        .0;
    let ghost = show_less_overlay();
    let ghost_s = StyleResolver::with_overlay(theme, &ghost);
    let show_less_w = show_less_key().intrinsic_size(list, &ghost_s).0;
    Some(GroupKeys {
        dismiss_all: Rect::new(x, y, dismiss_w, ACTION_KEY_H),
        show_less: Rect::new(
            layout.text_x + layout.text_w - show_less_w,
            y,
            show_less_w,
            ACTION_KEY_H,
        ),
    })
}

/// Rects of the listed arrivals' rows (not the "earlier" line) on a card
/// drawn at `rect`, newest first.
pub fn arrival_row_rects(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    rect: Rect,
) -> Vec<Rect> {
    let s = StyleResolver::new(theme);
    let layout = Layout::new(list, &s, view, rect.x, rect.width);
    match (&view.arrivals, layout.list_rect(rect)) {
        (Some(arrivals), Some(well)) => (0..arrivals.rows.len())
            .map(|i| row_rect(well, i))
            .collect(),
        _ => Vec::new(),
    }
}

/// Rect of the × key on a listed arrival's row: 3 px in from its right end.
/// It only shows (and only takes clicks) while the row is hovered.
pub fn arrival_close_rect(theme: &Theme, row: Rect) -> Rect {
    let s = StyleResolver::new(theme);
    let [w, h] = close_key().outer_size(&s);
    Rect::new(
        row.right() - ROW_CLOSE_INSET_R - w,
        row.y + ROW_CLOSE_INSET_T,
        w,
        h,
    )
}

/// Paint the sunken well listing a group's arrivals, highlighting row
/// `hovered`.
fn draw_arrivals(
    list: &mut DrawList,
    s: &StyleResolver,
    arrivals: &ArrivalList,
    well: Rect,
    time_w: f32,
    hovered: Option<usize>,
) {
    let surface = QuadStyle {
        background: Background::Solid(hex(0x0b0d0f)),
        border_widths: EdgeWidths::uniform(LIST_BORDER),
        border_color: hex(0x050607),
        corner_radii: CornerRadii::default(),
    };
    paint_surface(
        list,
        well,
        surface,
        &[shadow(0.0, 1.0, 3.0, black(0.6), true)],
        |list| {
            let lines = arrivals
                .rows
                .iter()
                .map(|row| (Some(row.time.as_str()), row.message.as_str(), Ink::Row))
                .chain(
                    arrivals
                        .earlier
                        .iter()
                        .map(|e| (None, e.as_str(), Ink::Muted)),
                );
            for (i, (time, text, ink)) in lines.enumerate() {
                let r = row_rect(well, i);
                if hovered == Some(i) {
                    list.quad(r.x, r.y, r.width, r.height, white(0.035));
                }
                // Each row's faint bottom rule.
                list.quad(r.x, r.bottom() - 1.0, r.width, 1.0, white(0.025));
                let x = r.x + ROW_PAD_L;
                if let Some(time) = time {
                    let mut block = row_time_block(s, time, x, 0.0);
                    block.y = r.y + (ROW_H - list.measure_block(&block).1) * 0.5;
                    list.text(block);
                }
                let text_x = x + time_w + ROW_GAP;
                let w = (r.right() - ROW_PAD_R - text_x).max(1.0);
                let mut block = row_text_block(s, text, ink, text_x, 0.0, w);
                block.y = r.y + (ROW_H - list.measure_block(&block).1) * 0.5;
                list.text(block);
            }
        },
    );
}

/// Draw an icon in its slot: bare, or on the light plate (a raised tile with
/// a 1 px dark edge, the logo fitted whole inside 4 px / 3 px of padding).
fn draw_icon(list: &mut DrawList, key: &str, backing: IconBacking, slot: Rect) {
    match backing {
        IconBacking::Bare => list.icon(key, slot.x, slot.y, slot.width, slot.height),
        IconBacking::Plate => {
            let surface = QuadStyle {
                background: Background::LinearGradient {
                    start: hex(0xeef1f4),
                    end: hex(0xd3d9de),
                    axis: GradientAxis::Vertical,
                },
                border_widths: EdgeWidths::uniform(BORDER),
                border_color: black(0.6),
                corner_radii: CornerRadii::uniform(RADIUS),
            };
            let shadows = [
                shadow(0.0, 1.0, 0.0, white(0.9), true),
                shadow(0.0, -1.0, 0.0, black(0.12), true),
            ];
            paint_surface(list, slot, surface, &shadows, |list| {
                let inner = plate_image_rect(slot);
                list.icon(key, inner.x, inner.y, inner.width, inner.height);
            });
        }
    }
}

/// Where the logo goes on a plate in `slot`: the square image fitted whole
/// (contain) in the padding box, centred.
fn plate_image_rect(slot: Rect) -> Rect {
    let w = slot.width - (BORDER + PLATE_PAD_X) * 2.0;
    let h = slot.height - (BORDER + PLATE_PAD_Y) * 2.0;
    let side = w.min(h);
    Rect::new(
        slot.x + (slot.width - side) * 0.5,
        slot.y + (slot.height - side) * 0.5,
        side,
        side,
    )
}

/// Draw the repeat chip after a title `title_w` wide, centred in the title
/// row at `y`.
fn draw_chip(
    list: &mut DrawList,
    s: &StyleResolver,
    layout: &Layout,
    view: &CardView,
    y: f32,
    title_w: f32,
) {
    let (w, h) = chip_size(list, s, view.repeats);
    let rect = Rect::new(
        layout.text_x + title_w + BADGE_GAP,
        y + (layout.title_h - h) * 0.5,
        w,
        h,
    );
    let surface = QuadStyle {
        background: Background::Solid(hex(0x0a0c0e)),
        border_widths: EdgeWidths::uniform(0.0),
        border_color: hex(0x000000),
        corner_radii: CornerRadii::uniform(RADIUS),
    };
    let shadows = [
        shadow(0.0, 1.0, 2.0, black(0.8), true),
        shadow(0.0, 1.0, 0.0, white(0.07), false),
    ];
    paint_surface(list, rect, surface, &shadows, |list| {
        list.text(chip_block(
            s,
            &chip_text(view.repeats),
            rect.x + CHIP_PAD_X,
            rect.y + CHIP_PAD_T,
        ));
    });
}

/// Rect of the × key on a card drawn at `rect`: its top-right corner, 5 px
/// in. The key only shows (and only takes clicks) while the card is hovered.
pub fn close_rect(theme: &Theme, rect: Rect) -> Rect {
    let s = StyleResolver::new(theme);
    let [w, h] = close_key().outer_size(&s);
    Rect::new(
        rect.right() - BORDER - CLOSE_INSET - w,
        rect.y + BORDER + CLOSE_INSET,
        w,
        h,
    )
}

/// Draw one card.
pub fn draw_card(list: &mut DrawList, theme: &Theme, view: &CardView, paint: CardPaint) {
    let s = StyleResolver::new(theme);
    let rect = paint.rect;
    let layout = Layout::new(list, &s, view, rect.x, rect.width);
    let [pad_t, _, pad_b, _] = view.kind.padding();
    let shadows = card_shadows(view.kind, paint.behind);
    let well = layout.list_rect(rect);
    let cursor = paint.controls.filter(|_| paint.hovered);
    let hovered_row = match (&view.arrivals, well, cursor) {
        (Some(arrivals), Some(well), Some((mx, my))) => {
            (0..arrivals.rows.len()).find(|&i| row_rect(well, i).contains(mx, my))
        }
        _ => None,
    };

    paint_surface(
        list,
        rect,
        card_surface(view.kind, paint.hovered),
        &shadows,
        |list| {
            // The status bar runs the full height of the padding box.
            list.quad(
                rect.x + BORDER,
                rect.y + BORDER,
                STATUS_BAR_W,
                (rect.height - BORDER * 2.0).max(1.0),
                status_color(theme, view.severity),
            );

            let top = rect.y + BORDER + pad_t;
            if let Some(key) = &view.icon_key {
                let slot = Rect::new(layout.content_x, top, ICON_SIZE, ICON_SIZE);
                draw_icon(list, key, view.icon_backing, slot);
            }

            let mut y = top;
            list.text(title_block(
                &s,
                view.title,
                layout.text_x,
                y,
                layout.title_w,
            ));
            if view.ongoing {
                let title_w = list
                    .measure_block(&title_block(&s, view.title, 0.0, 0.0, layout.title_w))
                    .0;
                let badge = Badge::new(BadgeTone::Draft);
                badge.draw(
                    list,
                    &s,
                    layout.text_x + title_w + BADGE_GAP,
                    y + (layout.title_h - badge.height()) * 0.5,
                    ONGOING_BADGE,
                );
            }
            if view.repeats > 1 {
                let title_w = list
                    .measure_block(&title_block(&s, view.title, 0.0, 0.0, layout.title_w))
                    .0;
                draw_chip(list, &s, &layout, view, y, title_w);
            }
            y += layout.title_h;

            if layout.has_body {
                y += TEXT_GAP;
                // One wrapped block, clipped to the animated reveal height.
                // Collapsed, it shows its first lines and ends in an
                // ellipsis when there is more; once it starts to expand the
                // whole text is laid out and the clip reveals it.
                let body_h = layout.body_h(paint.expand_t);
                let body = body_block(&s, view.message, layout.text_x, y, layout.text_w);
                let body = if paint.expand_t <= 0.0 {
                    body.with_max_lines(COLLAPSED_LINES)
                } else {
                    body
                };
                list.push_clip_viewport(Rect::new(layout.text_x, y, layout.text_w, body_h));
                list.text(body);
                list.pop_clip();
                y += body_h;
            }

            y += layout.meta_gap(paint.expand_t);
            if view.kind.pins_meta() {
                let bottom = rect.bottom() - BORDER - pad_b;
                y = y.max(bottom - layout.footer_h());
            }
            if view.via_server {
                list.phosphor_icon(
                    Rect::new(
                        layout.text_x,
                        y + (layout.meta_h - META_SIZE) / 2.0,
                        META_SIZE,
                        META_SIZE,
                    ),
                    PhosphorIcon::HardDrives,
                    s.ink(Ink::Muted),
                );
            }
            list.text(meta_block(
                &s,
                &view.meta,
                layout.text_x + layout.meta_icon_w,
                y,
                (layout.text_w - layout.meta_icon_w).max(1.0),
            ));
            if let (Some(arrivals), Some(well)) = (&view.arrivals, well) {
                draw_arrivals(list, &s, arrivals, well, layout.time_w, hovered_row);
            }
            if let Some(text) = &view.resolved {
                // The last line of the footer.
                let y = y + layout.footer_h() - layout.resolved_h;
                list.text(resolved_block(&s, text, layout.text_x, y, layout.text_w));
            }
        },
    );

    let Some((mouse_x, mouse_y)) = paint.controls else {
        return;
    };
    let actions = action_rects(list, theme, view, rect);
    let close = (paint.hovered && view.closable()).then(|| close_rect(theme, rect));
    let group_keys = group_key_rects(list, theme, view, rect);
    let row_close = hovered_row
        .zip(well)
        .map(|(i, well)| arrival_close_rect(theme, row_rect(well, i)));
    if actions.is_empty() && close.is_none() && group_keys.is_none() {
        return;
    }
    let input = InputState {
        mouse_x,
        mouse_y,
        ..Default::default()
    };
    let mut focus = FocusState::new();
    let (screen_w, screen_h) = (rect.right(), rect.bottom());
    let overlay = key_overlay(ACTION_KEY_H);
    let mut ctx =
        DrawContext::new(list, &mut focus, theme, &input, screen_w, screen_h).with_style(&overlay);
    let running = is_running(view);
    for (action, r) in view.actions.iter().zip(&actions) {
        action_button(action, running).draw(*r, &mut ctx);
    }
    if let Some(r) = close {
        close_key().draw(r, &mut ctx);
    }
    if let Some(keys) = group_keys {
        Button::new(view.dismiss_all_label()).draw(keys.dismiss_all, &mut ctx);
    }
    if let Some(r) = row_close {
        close_key().draw(r, &mut ctx);
    }
    if let Some(keys) = group_keys {
        let ghost = show_less_overlay();
        let mut focus = FocusState::new();
        let mut ctx = DrawContext::new(list, &mut focus, theme, &input, screen_w, screen_h)
            .with_style(&ghost);
        show_less_key().draw(keys.show_less, &mut ctx);
    }
    // Busy dots on the face of a running action's (held) key.
    let busy = busy_overlay(theme);
    let busy_s = StyleResolver::with_overlay(theme, &busy);
    let travel = busy_s.scalar(StyleKey::Travel);
    for (action, r) in view.actions.iter().zip(&actions) {
        if action.state == Some(ActionState::Loading) {
            let center = (
                r.x + r.width * 0.5,
                r.y + travel + (r.height - travel) * 0.5,
            );
            wgpu_gameui::dots(list, &busy_s, center, busy_phase());
        }
    }
}

/// Phase of the busy dots' one-second pulse, from the wall clock so every
/// frame picks up where the last left off.
fn busy_phase() -> f32 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_millis() % 1000) as f32 / 1000.0
}

/// Scale factor for a card at the given stack index. Index 0 = topmost = 1.0.
pub fn stack_scale(index: usize) -> f32 {
    1.0 - index as f32 * STACK_SHRINK
}

/// Position a stacked card so at least one additional peek remains visible below
/// the foreground card. The top-edge offset alone is insufficient when cards have
/// different heights: a short card could otherwise be completely covered.
fn stack_y(front_height: f32, card_height: f32, stack_index: f32) -> f32 {
    let peek_offset = stack_index * STACK_PEEK;
    peek_offset.max(front_height + peek_offset - card_height)
}

fn overflow_label(total: usize) -> Option<String> {
    (total > MAX_VISIBLE).then(|| format!("{total} notifications total"))
}

fn ongoing_label(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "{count} ongoing notification{}",
            if count == 1 { "" } else { "s" }
        )
    })
}

/// Vertical origin for popup cards: the margin, plus the ongoing label when
/// there is one.
pub fn popup_cards_y(ongoing_count: usize) -> f32 {
    if ongoing_count > 0 {
        MARGIN + LABEL_H + LABEL_GAP
    } else {
        MARGIN
    }
}

/// Where the front popup card sits at reveal `expand_t` (settled, unscaled).
/// Click handling and hover tracking use this, so they agree with drawing.
pub fn popup_front_rect(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    ongoing_count: usize,
    expand_t: f32,
) -> Rect {
    Rect::new(
        MARGIN,
        popup_cards_y(ongoing_count),
        CARD_W,
        card_height(list, theme, view, CARD_W, expand_t),
    )
}

/// Draw a stack label (the ongoing / overflow counts): plain muted text,
/// centred over the cards, its padded box's top at `y`, in its own layer.
fn draw_label(layers: &mut LayerStack, theme: &Theme, name: &str, label: &str, y: f32) {
    let s = StyleResolver::new(theme);
    let rect = Rect::new(MARGIN, y, CARD_W, LABEL_H);
    layers.push_popup(rect);
    let list = layers.current_mut();
    list.push_debug_scope_rect(name, rect);
    list.text(
        s.sans_block(label, rect.x, y + LABEL_PAD, TextSize::Row, Ink::Muted)
            .with_line_height(LABEL_LINE_H)
            .with_max_width(CARD_W)
            .with_align(wgpu_gameui::TextAlign::Center),
    );
    list.pop_debug_scope();
    layers.pop_layer();
}

/// Build a complete popup frame and return its required logical height.
///
/// This is shared by the live window and headless tests so validation and
/// screenshots exercise exactly the geometry presented to users. `cursor` is
/// the pointer in window coordinates; it drives the front card's key hover.
#[allow(clippy::too_many_arguments)]
pub fn build_popup_frame(
    layers: &mut LayerStack,
    theme: &Theme,
    notifications: &[Notification],
    ongoing_count: usize,
    topmost_hovered: bool,
    topmost_expand_t: f32,
    anim_t: f32,
    cursor: (f32, f32),
) -> f32 {
    layers.clear();
    let cards_y = popup_cards_y(ongoing_count);
    if let Some(label) = ongoing_label(ongoing_count) {
        draw_label(layers, theme, "popup.ongoing_label", &label, MARGIN);
    }

    let count = notifications.len().min(MAX_VISIBLE);
    let views: Vec<CardView> = notifications[..count].iter().map(CardView::popup).collect();
    let front_height = views.first().map_or(0.0, |view| {
        let scale = stack_scale(1) + (stack_scale(0) - stack_scale(1)) * anim_t;
        card_height(layers.base_mut(), theme, view, CARD_W, topmost_expand_t) * scale
    });
    let mut bottom = if count > 0 {
        cards_y + front_height
    } else {
        cards_y - LABEL_GAP
    };

    // A DrawList groups primitives by render pass (all geometry, then all text),
    // so cards that overlap cannot share one list: text from a rear card would be
    // painted after the foreground card's background. Give each card a complete
    // layer so gameui composites background + icon + text before the next card.
    for index in (0..count).rev() {
        let notification = &notifications[index];
        let view = &views[index];
        let is_front = index == 0;
        let animation_index = index as f32 + (1.0 - anim_t);
        let expand_t = if is_front { topmost_expand_t } else { 0.0 };
        let scale = stack_scale(index + 1) + (stack_scale(index) - stack_scale(index + 1)) * anim_t;
        let card_h = card_height(layers.base_mut(), theme, view, CARD_W, expand_t) * scale;
        let card_w = CARD_W * scale;
        let card_x = MARGIN + (CARD_W - card_w) * 0.5;
        let y = cards_y + stack_y(front_height, card_h, animation_index);
        bottom = bottom.max(y + card_h);

        let rect = Rect::new(card_x, y, card_w, card_h);
        let ink = card_ink_rect(view.kind, !is_front, rect);
        layers.push_popup(ink);
        let list = layers.current_mut();
        list.push_debug_scope_rect(format!("popup.card.{}", notification.id), ink);
        draw_card(
            list,
            theme,
            view,
            CardPaint {
                rect,
                expand_t,
                hovered: is_front && topmost_hovered,
                controls: is_front.then_some(cursor),
                behind: !is_front,
            },
        );
        list.pop_debug_scope();
        layers.pop_layer();
    }

    if let Some(label) = overflow_label(notifications.len()) {
        let y = bottom + LABEL_GAP;
        draw_label(layers, theme, "popup.overflow_label", &label, y);
        bottom = y + LABEL_H;
    }

    bottom + MARGIN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{Action, NotificationPayload};
    use wgpu_gameui::{DebugReport, HeadlessGpu, shared_font_system};

    const FRAME_W: f32 = POPUP_W;
    const AWAY: (f32, f32) = (-1000.0, -1000.0);

    fn notification(id: i64, message: &str, actions: &[&str]) -> Notification {
        Notification::from_payload(
            id,
            "test://server".to_string(),
            "Test server".to_string(),
            NotificationPayload {
                source: "Tests".to_string(),
                title: format!("Notification {id}"),
                message: message.to_string(),
                status: "info".to_string(),
                actions: actions
                    .iter()
                    .map(|label| Action {
                        label: (*label).to_string(),
                        url: String::new(),
                        method: String::new(),
                        headers: Default::default(),
                        body: String::new(),
                        open: false,
                    })
                    .collect(),
                duration: 0,
                store_on_expire: true,
                lifecycle: None,
                ..serde_json::from_str("{}").expect("empty payload must deserialize")
            },
        )
    }

    fn validate(notifications: &[Notification], expand_t: f32) -> (LayerStack, f32) {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &Theme::forge(),
            notifications,
            0,
            false,
            expand_t,
            1.0,
            AWAY,
        );
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        let expected_layers =
            notifications.len().min(MAX_VISIBLE) + usize::from(notifications.len() > MAX_VISIBLE);
        assert_eq!(layers.layers().len(), expected_layers);
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| layer.list.dropped_degenerate() == 0),
            "{}",
            report.to_text()
        );
        (layers, height)
    }

    #[test]
    fn a_repeated_toast_counts_its_arrivals_after_the_title() {
        let mut repeated = notification(1, "Renewed again", &[]);
        let once = notification(2, "Renewed once", &[]);
        for _ in 0..2 {
            repeated.earlier.push(crate::notification::Arrival {
                payload: repeated.payload.clone(),
                created_at: chrono::Utc::now(),
            });
        }
        let (mut layers, height) = validate(&[repeated], 0.0);
        let text =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()))
                .to_text();
        assert!(text.contains("×3"), "{text}");

        let (mut layers, height) = validate(&[once], 0.0);
        let text =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()))
                .to_text();
        assert!(!text.contains("×"), "{text}");
    }

    #[test]
    fn popup_minimal_frame_is_layout_clean() {
        let notifications = [notification(1, "A short message", &[])];
        let (_, height) = validate(&notifications, 0.0);
        assert!(height > 0.0);
    }

    #[test]
    fn popup_collapsed_and_expanded_long_message_are_layout_clean() {
        let notifications = [notification(
            1,
            // Long enough that the expanded card outgrows a toast's resting
            // height.
            &"A long notification message that wraps over several lines so both the collapsed viewport and the fully expanded frame are validated. ".repeat(3),
            &[],
        )];
        let (_, collapsed) = validate(&notifications, 0.0);
        let (_, expanded) = validate(&notifications, 1.0);
        assert!(expanded > collapsed);
    }

    #[test]
    fn popup_actions_and_stack_are_layout_clean() {
        let notifications = [
            notification(1, "Top card", &["Open", "Dismiss"]),
            notification(2, "Second card", &[]),
            notification(3, "Third card", &[]),
        ];
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        assert!(report.node("popup.card.1").is_some());
        assert!(report.node("popup.card.2").is_some());
        assert!(report.node("popup.card.3").is_some());
    }

    #[test]
    fn popup_overflow_indicator_reports_total_notification_count() {
        let notifications = (1..=7)
            .map(|id| notification(id, "Queued notification", &[]))
            .collect::<Vec<_>>();
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        let label = report
            .node("popup.overflow_label")
            .expect("overflow label should be present");
        assert!(label.bounds.y >= height - MARGIN - LABEL_H);
        assert_eq!(
            overflow_label(notifications.len()).as_deref(),
            Some("7 notifications total")
        );
    }

    #[test]
    fn popup_ongoing_indicator_renders_without_cards() {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(&mut layers, &Theme::forge(), &[], 1, false, 0.0, 1.0, AWAY);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        assert!(report.node("popup.ongoing_label").is_some());
        assert_eq!(ongoing_label(1).as_deref(), Some("1 ongoing notification"));
        assert!(height > LABEL_H);
    }

    #[test]
    fn popup_ongoing_indicator_moves_cards_below_it() {
        let notifications = [notification(1, "Visible notification", &[])];
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &Theme::forge(),
            &notifications,
            2,
            false,
            0.0,
            1.0,
            AWAY,
        );
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        // The card's own rect (its layer also covers the shadow) starts
        // below the label.
        let view = CardView::popup(&notifications[0]);
        let card = popup_front_rect(layers.base_mut(), &Theme::forge(), &view, 2, 0.0);
        let label = report.node("popup.ongoing_label").unwrap().bounds;
        assert!(card.y >= label.bottom() + LABEL_GAP);
        assert_eq!(ongoing_label(2).as_deref(), Some("2 ongoing notifications"));
    }

    #[test]
    fn popup_at_visible_limit_has_no_overflow_indicator() {
        let notifications = (1..=MAX_VISIBLE as i64)
            .map(|id| notification(id, "Visible notification", &[]))
            .collect::<Vec<_>>();
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        assert!(report.node("popup.overflow_label").is_none());
        assert_eq!(overflow_label(notifications.len()), None);
    }

    #[test]
    fn each_overlapping_card_has_its_own_render_layer() {
        let notifications = [
            notification(1, "Front card", &[]),
            notification(2, "Rear card", &[]),
        ];
        let (layers, _) = validate(&notifications, 0.0);
        assert_eq!(layers.layers().len(), 2);
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| !layer.list.texts.is_empty())
        );
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| layer.list.chrome_instances().next().is_some())
        );
    }

    #[test]
    fn shorter_stacked_cards_still_peek_below_a_tall_front_card() {
        let front_height = 126.0;
        let short_height = 76.0;
        let y = stack_y(front_height, short_height, 1.0);
        assert_eq!(y + short_height, front_height + STACK_PEEK);
    }

    #[test]
    fn overlapping_popup_cards_have_opaque_backgrounds() {
        for kind in [CardKind::Toast, CardKind::Center] {
            for hovered in [false, true] {
                match card_surface(kind, hovered).background {
                    Background::LinearGradient { start, end, .. } => {
                        assert_eq!(start[3], 1.0);
                        assert_eq!(end[3], 1.0);
                    }
                    other => panic!("expected a gradient card fill, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn popup_shadow_fits_inside_the_window_margin() {
        let card = Rect::new(MARGIN, MARGIN, CARD_W, 80.0);
        for behind in [false, true] {
            let ink = card_ink_rect(CardKind::Toast, behind, card);
            assert!(ink.x >= 0.0 && ink.y >= 0.0, "{ink:?}");
            assert!(ink.right() <= POPUP_W, "{ink:?}");
            assert!(ink.bottom() <= card.bottom() + MARGIN, "{ink:?}");
        }
    }

    #[test]
    fn toasts_keep_their_resting_height_and_center_cards_fit_content() {
        let theme = Theme::forge();
        let notification = notification(1, "Short", &[]);
        let mut list = DrawList::with_font_system(shared_font_system());
        let toast = CardView::popup(&notification);
        assert_eq!(
            card_height(&mut list, &theme, &toast, CARD_W, 0.0),
            TOAST_MIN_H
        );
        let center = CardView {
            kind: CardKind::Center,
            ..toast
        };
        assert!(card_height(&mut list, &theme, &center, CARD_W, 0.0) < TOAST_MIN_H);
    }

    #[test]
    fn controls_sit_inside_the_card() {
        let theme = Theme::forge();
        let notification = notification(1, "Body", &["Open", "Snooze"]);
        let view = CardView::popup(&notification);
        let mut list = DrawList::with_font_system(shared_font_system());
        let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
        let actions = action_rects(&mut list, &theme, &view, rect);
        assert_eq!(actions.len(), 2);
        let close = close_rect(&theme, rect);
        for r in actions.iter().chain(std::iter::once(&close)) {
            assert!(
                r.x >= rect.x && r.right() <= rect.right(),
                "{r:?} in {rect:?}"
            );
            assert!(
                r.y >= rect.y && r.bottom() <= rect.bottom(),
                "{r:?} in {rect:?}"
            );
        }
        assert!(actions[0].right() < actions[1].x);
        assert!(!close.contains(actions[1].x, actions[1].y));
    }

    #[test]
    fn every_card_shows_its_close_key_only_while_hovered() {
        let theme = Theme::forge();
        let no_actions: &[&str] = &[];
        for actions in [no_actions, &["Open"]] {
            let mut local = notification(1, "Body", actions);
            local.server_key = LOCAL_SERVER_KEY.to_string();
            local.server_label = LOCAL_SERVER_LABEL.to_string();
            let view = CardView::popup(&local);
            for hovered in [false, true] {
                let mut list = DrawList::with_font_system(shared_font_system());
                let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
                draw_card(
                    &mut list,
                    &theme,
                    &view,
                    CardPaint {
                        rect,
                        expand_t: 0.0,
                        hovered,
                        controls: Some(AWAY),
                        behind: false,
                    },
                );
                assert_eq!(list.icons_msdf.len(), usize::from(hovered));
            }
        }
    }

    fn resolved_elsewhere() -> Notification {
        let mut n = notification(
            1,
            "v1.2.3 is ready. Approve to roll it out to all regions.",
            &["Approve", "Reject"],
        );
        n.payload.exclusive = true;
        n.payload.status = "warning".to_string();
        n.resolved = Some(Resolution {
            by: "laptop".to_string(),
            action: "Approve".to_string(),
        });
        n
    }

    #[test]
    fn a_toast_resolved_elsewhere_says_who_in_place_of_its_keys() {
        let n = resolved_elsewhere();
        let view = CardView::popup(&n);
        assert!(view.actions.is_empty());
        assert_eq!(view.severity, Severity::Success);
        assert_eq!(
            view.resolved.as_deref(),
            Some("\u{2713} Resolved by laptop \u{b7} Approve")
        );
        let (mut layers, height) = validate(&[n], 0.0);
        let text =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()))
                .to_text();
        assert!(text.contains("Resolved by laptop"), "{text}");
        assert!(!text.contains("Reject"), "{text}");
    }

    #[test]
    fn a_resolved_toast_keeps_its_resting_height_and_has_no_close_key() {
        let theme = Theme::forge();
        let mut n = resolved_elsewhere();
        n.server_key = LOCAL_SERVER_KEY.to_string();
        n.server_label = LOCAL_SERVER_LABEL.to_string();
        let view = CardView::popup(&n);
        assert!(!view.closable());
        let mut list = DrawList::with_font_system(shared_font_system());
        assert_eq!(
            card_height(&mut list, &theme, &view, CARD_W, 0.0),
            TOAST_MIN_H
        );
        let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
        draw_card(
            &mut list,
            &theme,
            &view,
            CardPaint {
                rect,
                expand_t: 0.0,
                hovered: true,
                controls: Some(AWAY),
                behind: false,
            },
        );
        assert_eq!(list.icons_msdf.len(), 0);
    }

    #[test]
    fn a_resolution_without_a_client_name_credits_another_client() {
        let unnamed = Resolution {
            by: " ".to_string(),
            action: "Approve".to_string(),
        };
        assert_eq!(
            resolved_text(&unnamed),
            "\u{2713} Resolved by another client \u{b7} Approve"
        );
        let no_label = Resolution {
            by: "laptop".to_string(),
            action: String::new(),
        };
        assert_eq!(resolved_text(&no_label), "\u{2713} Resolved by laptop");
    }

    /// Bounds of an icon draw: its left, top, width and height.
    fn icon_bounds(draw: &wgpu_gameui::IconDraw) -> (f32, f32, f32, f32) {
        let [tl, _, br, _] = draw.corners;
        (tl[0], tl[1], br[0] - tl[0], br[1] - tl[1])
    }

    fn drawn_icon(backing: IconBacking) -> ((f32, f32, f32, f32), Rect) {
        let theme = Theme::forge();
        let mut n = notification(1, "Body", &[]);
        n.icon = Some(image::RgbaImage::new(48, 48));
        n.icon_backing = backing;
        let view = CardView::popup(&n);
        let mut list = DrawList::with_font_system(shared_font_system());
        let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
        draw_card(
            &mut list,
            &theme,
            &view,
            CardPaint {
                rect,
                expand_t: 0.0,
                hovered: false,
                controls: None,
                behind: false,
            },
        );
        assert_eq!(list.icons.len(), 1);
        let [pad_t, _, _, pad_l] = CardKind::Toast.padding();
        let slot = Rect::new(
            rect.x + BORDER + pad_l,
            rect.y + BORDER + pad_t,
            ICON_SIZE,
            ICON_SIZE,
        );
        (icon_bounds(&list.icons[0]), slot)
    }

    #[test]
    fn a_bare_icon_fills_its_slot() {
        let (bounds, slot) = drawn_icon(IconBacking::Bare);
        assert_eq!(bounds, (slot.x, slot.y, slot.width, slot.height));
    }

    #[test]
    fn a_plated_logo_is_fitted_whole_inside_the_plate_padding() {
        let (bounds, slot) = drawn_icon(IconBacking::Plate);
        // 32 px slot, 1 px edge, 4 px / 3 px padding: a 24 × 22 box, so the
        // square logo is 22 px, centred.
        assert_eq!(bounds, (slot.x + 5.0, slot.y + 5.0, 22.0, 22.0));
    }

    #[test]
    fn a_plated_icon_card_is_layout_clean() {
        let mut n = notification(
            1,
            "5xx rate above 2% for 5 minutes on api-prod.",
            &["Open Console"],
        );
        n.icon = Some(image::RgbaImage::new(48, 48));
        n.icon_backing = IconBacking::Plate;
        validate(&[n], 0.0);
    }

    #[test]
    fn only_cards_with_nothing_to_act_on_dismiss_on_a_body_click() {
        let plain = notification(1, "Body", &[]);
        assert!(CardView::popup(&plain).body_click_dismisses());
        let actionable = notification(2, "Body", &["Open"]);
        let mut view = CardView::popup(&actionable);
        assert!(!view.body_click_dismisses());
        view.actions[0].state = Some(ActionState::Disabled);
        assert!(view.body_click_dismisses());
    }

    #[test]
    fn a_running_action_key_is_wide_enough_for_its_busy_dots() {
        let theme = Theme::forge();
        let mut running = notification(1, "Body", &["Go", "Snooze"]);
        running.action_states = vec![ActionState::Loading, ActionState::Idle];
        let view = CardView::popup(&running);
        let mut list = DrawList::with_font_system(shared_font_system());
        let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
        let keys = action_rects(&mut list, &theme, &view, rect);
        assert!(keys[0].width >= LOADING_KEY_MIN_W);
        assert!(keys[0].right() < keys[1].x);
    }

    #[test]
    fn long_messages_overflow_and_expand() {
        let theme = Theme::forge();
        let long = notification(1, &"word ".repeat(80), &[]);
        let short = notification(2, "Short", &[]);
        let mut list = DrawList::with_font_system(shared_font_system());
        let long_view = CardView::popup(&long);
        assert!(message_overflows(&mut list, &theme, &long_view, CARD_W));
        assert!(!message_overflows(
            &mut list,
            &theme,
            &CardView::popup(&short),
            CARD_W
        ));
        let collapsed = card_height(&mut list, &theme, &long_view, CARD_W, 0.0);
        let expanded = card_height(&mut list, &theme, &long_view, CARD_W, 1.0);
        assert!(expanded > collapsed);
    }

    #[test]
    fn a_collapsed_body_ends_in_an_ellipsis_and_an_expanding_one_shows_it_all() {
        let theme = Theme::forge();
        let long = notification(1, &"word ".repeat(80), &[]);
        let view = CardView::popup(&long);
        for (expand_t, lines) in [(0.0, Some(COLLAPSED_LINES)), (0.5, None), (1.0, None)] {
            let mut list = DrawList::with_font_system(shared_font_system());
            let h = card_height(&mut list, &theme, &view, CARD_W, expand_t);
            draw_card(
                &mut list,
                &theme,
                &view,
                CardPaint {
                    rect: Rect::new(0.0, 0.0, CARD_W, h),
                    expand_t,
                    hovered: false,
                    controls: None,
                    behind: false,
                },
            );
            let body = list
                .texts
                .iter()
                .find(|block| block.content.as_str() == view.message)
                .expect("the body is drawn")
                .clone();
            assert_eq!(body.max_lines, lines, "at {expand_t}");
            let drawn = list.measure_block(&body).1;
            let line_h = body.line_height;
            match lines {
                Some(n) => assert!((drawn - line_h * n as f32).abs() < 0.5, "{drawn}"),
                None => assert!(drawn > line_h * COLLAPSED_LINES as f32, "{drawn}"),
            }
        }
    }

    #[test]
    fn meta_line_names_the_server_only_for_remote_notifications() {
        assert!(via_server("wss://home/ws", "home"));
        assert!(!via_server(LOCAL_SERVER_KEY, LOCAL_SERVER_LABEL));
        assert!(via_server("", "home"));
        assert!(!via_server("", LOCAL_SERVER_LABEL));
        assert!(!via_server("", ""));

        assert_eq!(meta_text("sso", true, "home", false, None), "sso · home");
        assert_eq!(meta_text("sso", false, "local", false, None), "sso");
        assert_eq!(
            meta_text("", true, "home", false, Some("5m ago")),
            "home · 5m ago"
        );
        assert_eq!(
            meta_text("", false, "local", false, Some("just now")),
            "local · just now"
        );
        assert_eq!(
            meta_text("ci", true, "home", true, Some("2 min ago")),
            "ci · home · exclusive · 2 min ago"
        );
    }

    #[test]
    fn remote_cards_draw_a_server_icon_and_local_cards_do_not() {
        let theme = Theme::forge();
        let remote = notification(1, "From a server", &[]);
        let mut local = notification(2, "From this machine", &[]);
        local.server_key = LOCAL_SERVER_KEY.to_string();
        local.server_label = LOCAL_SERVER_LABEL.to_string();

        let remote_view = CardView::popup(&remote);
        assert!(remote_view.via_server);
        assert_eq!(remote_view.meta, "Tests · Test server");
        let local_view = CardView::popup(&local);
        assert!(!local_view.via_server);
        assert_eq!(local_view.meta, "Tests");

        for (view, icons) in [(&remote_view, 1), (&local_view, 0)] {
            let mut list = DrawList::with_font_system(shared_font_system());
            let rect = Rect::new(
                0.0,
                0.0,
                CARD_W,
                card_height(&mut list, &theme, view, CARD_W, 0.0),
            );
            draw_card(
                &mut list,
                &theme,
                view,
                CardPaint {
                    rect,
                    expand_t: 0.0,
                    hovered: false,
                    controls: None,
                    behind: false,
                },
            );
            assert_eq!(list.icons_msdf.len(), icons);
            DebugReport::measured(&mut list, rect).assert_clean();
        }
    }

    #[test]
    fn status_strings_map_to_severity() {
        assert_eq!(severity("success"), Severity::Success);
        assert_eq!(severity("warning"), Severity::Warning);
        assert_eq!(severity("error"), Severity::Error);
        assert_eq!(severity("info"), Severity::Info);
        assert_eq!(severity("anything else"), Severity::Info);
    }

    /// Generates a PNG and matching text/JSON layout report for manual review:
    /// `cargo test -p cross-notifier-daemon popup_screenshot -- --ignored --nocapture`
    #[test]
    #[ignore = "writes a visual-inspection artifact and requires a wgpu adapter"]
    fn popup_screenshot() {
        let Some(mut gpu) = HeadlessGpu::new() else {
            eprintln!("No headless wgpu adapter; skipping popup screenshot");
            return;
        };
        let theme = Theme::forge();
        let mut front = notification(
            1,
            "This expanded notification demonstrates wrapped content and action controls, with enough text to need the hover expansion.",
            &["Open", "Retry", "Dismiss"],
        );
        front.action_states = vec![ActionState::Idle, ActionState::Error, ActionState::Loading];
        let mut rear = notification(2, "A notification stacked behind the first card.", &[]);
        rear.payload.status = "warning".to_string();
        let notifications = [front, rear];
        let mut layers = gpu.layer_stack();
        // Hover the first action button so its hover face shows.
        let mut probe = DrawList::with_font_system(shared_font_system());
        let view = CardView::popup(&notifications[0]);
        let rect = popup_front_rect(&mut probe, &theme, &view, 2, 1.0);
        let first = action_rects(&mut probe, &theme, &view, rect)[0];
        let cursor = (first.x + 4.0, first.y + 4.0);
        let height = build_popup_frame(
            &mut layers,
            &theme,
            &notifications,
            2,
            true,
            1.0,
            1.0,
            cursor,
        );
        let size = (FRAME_W as u32, height.ceil() as u32);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/popup");
        report.write_to_dir(output).expect("write popup report");
        let pixels = gpu.capture_layers(&layers, size, wgpu_gameui::Srgb::TRANSPARENT);
        wgpu_gameui::write_png(output.join("frame.png"), &pixels, size)
            .expect("write popup screenshot");
        println!("wrote {}", output.join("frame.png").display());

        // Collapsed and not hovered: the front body is clamped to its first
        // lines and ends in an ellipsis.
        let height = build_popup_frame(
            &mut layers,
            &theme,
            &notifications,
            2,
            false,
            0.0,
            1.0,
            (-1.0, -1.0),
        );
        let size = (FRAME_W as u32, height.ceil() as u32);
        let pixels = gpu.capture_layers(&layers, size, wgpu_gameui::Srgb::TRANSPARENT);
        wgpu_gameui::write_png(output.join("collapsed.png"), &pixels, size)
            .expect("write collapsed popup screenshot");
        println!("wrote {}", output.join("collapsed.png").display());

        // Resolved by another client (the design's "exclusive · resolved
        // elsewhere" toast).
        let resolved = [resolved_elsewhere()];
        let height = build_popup_frame(
            &mut layers,
            &theme,
            &resolved,
            0,
            false,
            0.0,
            1.0,
            (-1.0, -1.0),
        );
        let size = (FRAME_W as u32, height.ceil() as u32);
        let pixels = gpu.capture_layers(&layers, size, wgpu_gameui::Srgb::TRANSPARENT);
        wgpu_gameui::write_png(output.join("resolved.png"), &pixels, size)
            .expect("write resolved popup screenshot");
        println!("wrote {}", output.join("resolved.png").display());

        // A dark logo (dark wordmark, orange smile) bare and on its plate
        // (the design's two "icon · logo" toasts).
        let mut logo = image::RgbaImage::new(48, 48);
        for (x, y, px) in logo.enumerate_pixels_mut() {
            if (12..28).contains(&y) && (4..44).contains(&x) {
                *px = image::Rgba([0x23, 0x2f, 0x3e, 255]);
            } else if (32..37).contains(&y) && (8..40).contains(&x) {
                *px = image::Rgba([0xff, 0x99, 0x00, 255]);
            }
        }
        assert_eq!(crate::icon::backing(&logo), IconBacking::Plate);
        for (name, backing) in [
            ("logo-bare", IconBacking::Bare),
            ("logo-plate", IconBacking::Plate),
        ] {
            let mut n = notification(
                1,
                "5xx rate above 2% for 5 minutes on api-prod (ap-northeast-1).",
                &["Open Console"],
            );
            n.payload.title = "CloudWatch alarm: api-5xx-rate".to_string();
            n.payload.status = "error".to_string();
            n.icon = Some(logo.clone());
            n.icon_backing = backing;
            gpu.renderer()
                .load_image_rgba8(
                    "popup-1",
                    48,
                    48,
                    logo.as_raw(),
                    wgpu_gameui::Placement::Own,
                )
                .expect("load logo");
            let cards = [n];
            let height = build_popup_frame(
                &mut layers,
                &theme,
                &cards,
                0,
                false,
                0.0,
                1.0,
                (-1.0, -1.0),
            );
            let size = (FRAME_W as u32, height.ceil() as u32);
            let pixels = gpu.capture_layers(&layers, size, wgpu_gameui::Srgb::TRANSPARENT);
            let path = output.join(format!("{name}.png"));
            wgpu_gameui::write_png(&path, &pixels, size).expect("write logo screenshot");
            println!("wrote {}", path.display());
        }
    }
}
